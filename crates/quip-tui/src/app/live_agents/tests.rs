use super::*;
use crate::app::{
    Update,
    render::Clock,
    tests::{attached, fullscreen_chat, key, redraw, running, screen, wheel},
};
use crossterm::event::{KeyCode, KeyModifiers};
use quip_types::{AgentState, BranchId, MailboxSummary, RunId};
use std::time::Duration;

fn child(name: &str) -> ActiveAgent {
    ActiveAgent {
        agent_id: SessionId::new(),
        assignment_event: Some(123),
        name: name.into(),
        model: Some("local-qwen4".into()),
        effort: Some("high".into()),
        context_tokens: None,
        run_id: Some(RunId::new()),
        started_at_ms: 1_000,
        model_wait_started_at_ms: None,
        phase: Some(TurnPhase::Generating),
        state: AgentState::Running,
    }
}

fn children(app: &mut App, active_agents: Vec<ActiveAgent>) {
    app.update(Update::MailboxSummary {
        session_id: app.session.as_ref().unwrap().id,
        summary: Some(Box::new(MailboxSummary {
            active_agents,
            ..Default::default()
        })),
    });
}

fn press(app: &mut App, keys: &mpsc::Sender<Action>, code: KeyCode) {
    assert!(!app.key(key(code, KeyModifiers::NONE), keys));
}

#[test]
fn double_clear_pins_assignments_and_waits_for_the_daemon_before_closing() {
    for working in [false, true] {
        let mut app = attached();
        super::super::tests::prime_patch_subscription(&mut app);
        let session_id = app.session.as_ref().unwrap().id;
        app.update(Update::GoalCard {
            session_id,
            goal: None,
        });
        let mut run = running(&app);
        if working {
            app.update(Update::Run(Some(run.clone())));
        }
        let (tx, mut rx) = mpsc::channel(8);
        let ctrl = key(KeyCode::Char('c'), KeyModifiers::CONTROL);
        let first = child("Ada");
        let id = first.agent_id;
        children(&mut app, vec![first.clone()]);
        assert!(!app.key(ctrl, &tx));
        assert!(rx.try_recv().is_err());
        children(&mut app, vec![first, child("Kant")]);
        assert!(!app.key(ctrl, &tx));
        if working {
            assert!(matches!(rx.try_recv(), Ok(Action::Pause(target)) if target == run.lease()));
            run.pause_requested = true;
            assert!(!app.worker_update(Update::Run(Some(run)), &tx));
            assert!(!app.worker_update(Update::Accepted, &tx));
        }
        let Ok(Action::CancelAgents {
            session_id: owner,
            assignments,
        }) = rx.try_recv()
        else {
            panic!("expected a cancellation request");
        };
        assert_eq!(owner, session_id);
        assert_eq!(assignments, [(id, 123)]);
        assert!(app.pending && app.input.closing);
        assert!(!app.worker_update(Update::Status("Reconnecting…".into()), &tx));
        assert!(app.worker_update(
            Update::AgentsCancelled {
                session_id,
                assignments,
                count: 1
            },
            &tx
        ));
        assert_eq!(app.active_agents()[0].name, "Kant");
        assert!(rx.try_recv().is_err());
    }
}

#[tokio::test(start_paused = true)]
async fn stalled_send_cannot_hold_double_clear_open_with_an_active_child() {
    use crate::app::{close::RECEIPT_WAIT, sleep_until};
    let mut app = attached();
    children(&mut app, vec![child("Ada")]);
    let (tx, mut rx) = mpsc::channel(4);
    app.editor.set_text("first message").unwrap();
    press(&mut app, &tx, KeyCode::Enter);
    assert!(matches!(rx.try_recv(), Ok(Action::Submit { .. })));
    app.editor.set_text("later draft").unwrap();
    press(&mut app, &tx, KeyCode::Enter);
    let clear = key(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert!(!app.key(clear, &tx));
    assert_eq!(app.editor.text(), "later draft");
    let before = std::time::Instant::now();
    assert!(!app.key(clear, &tx));
    let deadline = app.input.close_deadline.unwrap();
    assert!(deadline >= before + RECEIPT_WAIT);
    assert!(deadline <= std::time::Instant::now() + RECEIPT_WAIT);
    assert!(app.inline_document(100, 32).iter().any(|row| {
        let text = row.to_string();
        text.contains("ctrl+c detach now") && text.contains("delivery unconfirmed")
    }));
    // The UI's timer wakes even if the worker never reads the submit.
    sleep_until(Some(deadline)).await;
    assert!(app.input.close_deadline_elapsed());
    let warning = app.exit_warning().unwrap();
    assert!(warning.contains("delivery unconfirmed") && warning.contains("still be running"));
    assert!(warning.contains("draft was discarded"));
    assert!(!warning.contains("first message") && !warning.contains("later draft"));
    assert!(rx.try_recv().is_err());
}

#[test]
fn a_full_channel_keeps_the_displayed_assignment_until_the_stop_can_be_sent() {
    let mut app = attached();
    let first = child("Ada");
    children(&mut app, vec![first.clone()]);
    let (tx, mut rx) = mpsc::channel(1);
    assert!(tx.try_send(Action::Latest).is_ok());
    let clear = key(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert!(!app.key(clear, &tx));
    assert!(!app.key(clear, &tx));
    assert!(app.needs_close_slot());
    let deadline = app.input.close_deadline;
    children(&mut app, vec![child("Ada")]);
    assert!(matches!(rx.try_recv(), Ok(Action::Latest)));
    assert!(!app.finish_close(&tx));
    assert_eq!(app.input.close_deadline, deadline);
    assert!(
        matches!(rx.try_recv(), Ok(Action::CancelAgents { assignments, .. })
        if assignments == [(first.agent_id, 123)])
    );
    assert!(!app.needs_close_slot());
}

#[test]
fn child_stop_waits_on_the_original_deadline_and_never_targets_a_replacement() {
    let mut app = attached();
    super::super::tests::prime_patch_subscription(&mut app);
    let first = child("Ada");
    children(&mut app, vec![first.clone()]);
    let (tx, mut rx) = mpsc::channel(4);
    app.editor.set_text("first message").unwrap();
    press(&mut app, &tx, KeyCode::Enter);
    assert!(matches!(rx.try_recv(), Ok(Action::Submit { .. })));
    let clear = key(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert!(!app.key(clear, &tx));
    assert!(!app.key(clear, &tx));
    let deadline = app.input.close_deadline.unwrap();
    children(&mut app, vec![child("Ada")]);
    assert!(!app.worker_update(Update::Accepted, &tx));
    assert!(
        matches!(rx.try_recv(), Ok(Action::CancelAgents { assignments, .. })
        if assignments == [(first.agent_id, 123)])
    );
    assert_eq!(app.input.close_deadline, Some(deadline));
    assert!(app.key(clear, &tx));
    let warning = app.exit_warning().unwrap();
    assert!(warning.contains("Stop unconfirmed") && !warning.contains("delivery"));
    assert!(rx.try_recv().is_err());
}

#[test]
fn escape_stops_children_when_the_parent_is_waiting_or_working_and_preserves_the_draft() {
    for working in [false, true] {
        let mut app = attached();
        super::super::tests::prime_patch_subscription(&mut app);
        let session_id = app.session.as_ref().unwrap().id;
        let mut run = running(&app);
        if working {
            app.update(Update::Run(Some(run.clone())));
        }
        let (tx, mut rx) = mpsc::channel(8);
        let first = child("Ada");
        let second = child("Turing");
        let expected = [(first.agent_id, 123), (second.agent_id, 123)];
        children(&mut app, vec![first, second]);
        app.editor.set_text("draft").unwrap();
        press(&mut app, &tx, KeyCode::Esc);
        if working {
            assert!(matches!(rx.try_recv(), Ok(Action::Pause(target)) if target == run.lease()));
            run.pause_requested = true;
            assert!(!app.worker_update(Update::Run(Some(run)), &tx));
            assert!(!app.worker_update(Update::Accepted, &tx));
        }
        let Ok(Action::CancelAgents { assignments, .. }) = rx.try_recv() else {
            panic!("expected cancellation of both children");
        };
        assert_eq!(assignments, expected);
        assert!(!app.worker_update(
            Update::AgentsCancelled {
                session_id,
                assignments,
                count: 2
            },
            &tx
        ));
        assert_eq!(app.editor.text(), "draft");
        assert!(!app.pending && app.active_agents().is_empty());
    }
}

#[test]
fn escape_restores_the_queue_across_pause_cleanup_while_stopping_agents() {
    for advance in [1, 2] {
        let mut app = attached();
        super::super::tests::prime_patch_subscription(&mut app);
        let (tx, mut rx) = mpsc::channel(8);
        let session_id = app.session.as_ref().unwrap().id;
        app.update(Update::GoalCard {
            session_id,
            goal: None,
        });
        let mut run = running(&app);
        let lease = run.lease();
        app.update(Update::Run(Some(run.clone())));
        children(&mut app, vec![child("Ada")]);
        app.editor.set_text("draft").unwrap();
        press(&mut app, &tx, KeyCode::Esc);
        assert!(matches!(rx.try_recv(), Ok(Action::Pause(target)) if target == lease));
        assert!(app.pause_restore.is_some(), "no restore after keypress");
        run.pause_requested = true;
        assert!(!app.worker_update(Update::Run(Some(run.clone())), &tx));
        assert!(!app.worker_update(Update::Accepted, &tx));
        let Ok(Action::CancelAgents { assignments, .. }) = rx.try_recv() else {
            panic!("expected cancellation");
        };
        run.state = quip_types::RunState::Paused;
        run.epoch += advance;
        assert!(!app.worker_update(Update::Run(Some(run)), &tx));
        assert!(app.pause_restore.is_some() && app.pending);
        assert_eq!(app.run.as_ref().unwrap().matches_pause(lease), advance == 1);
        // Leaving Running prompts the usual project trust refresh.
        assert!(
            matches!(rx.try_recv(), Ok(Action::ReadTrust { session_id: id, .. }) if id == session_id)
        );
        assert!(rx.is_empty());
        assert!(!app.worker_update(
            Update::AgentsCancelled {
                session_id,
                assignments,
                count: 1,
            },
            &tx
        ));
        if advance == 1 {
            assert!(app.restoring_inputs, "queue not requested, {}", app.status);
            assert!(matches!(rx.try_recv(), Ok(Action::TakeQueuedInputs {
                after_pause: Some(original), ..
            }) if original == lease));
        }
        assert!(rx.try_recv().is_err());
        assert_eq!(app.editor.text(), "draft");
    }
}

#[test]
fn a_refused_escape_never_turns_into_a_child_only_stop() {
    for waiting in [false, true] {
        let mut app = attached();
        super::super::tests::prime_patch_subscription(&mut app);
        let (tx, mut rx) = mpsc::channel(8);
        children(&mut app, vec![child("Ada")]);
        if waiting {
            app.mailbox.as_mut().unwrap().timer = Some(quip_types::ToolInvocationId::new());
        } else {
            app.update(Update::Run(Some(running(&app))));
        }
        app.editor.set_text("draft").unwrap();
        press(&mut app, &tx, KeyCode::Esc);
        let refusal = match rx.try_recv() {
            Ok(Action::Pause(_)) if !waiting => Update::Error {
                message: "Turn changed".into(),
                draft: None,
            },
            Ok(Action::CancelTimer(timer)) if waiting => Update::TimerCancelled {
                timer,
                cancelled: false,
            },
            _ => panic!("expected an interruption request"),
        };
        assert!(!app.worker_update(refusal, &tx));
        assert!(app.status.contains(if waiting {
            "no longer waiting"
        } else {
            "Turn changed"
        }));
        assert!(!app.pending && app.input.interrupt_agents.is_none());
        assert_eq!(app.editor.text(), "draft");
        assert_eq!(app.active_agents().len(), 1);
        assert!(rx.try_recv().is_err());
    }
}

#[test]
fn a_refused_agent_stop_keeps_the_chat_open_and_detach_never_stops_children() {
    let mut app = attached();
    super::super::tests::prime_patch_subscription(&mut app);
    let (tx, mut rx) = mpsc::channel(8);
    children(&mut app, vec![child("Ada")]);
    let ctrl = key(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert!(!app.key(ctrl, &tx));
    assert!(!app.key(ctrl, &tx));
    assert!(matches!(rx.try_recv(), Ok(Action::CancelAgents { .. })));
    assert!(!app.worker_update(
        Update::Error {
            message: "Assignment changed".into(),
            draft: None
        },
        &tx
    ));
    assert!(!app.input.closing && !app.pending);
    assert_eq!(app.active_agents().len(), 1);
    assert!(app.key(key(KeyCode::Char('d'), KeyModifiers::CONTROL), &tx));
    assert!(rx.try_recv().is_err());
}

#[test]
fn parent_title_animates_until_the_last_active_child_leaves() {
    let mut app = attached();
    let name = app.window_title();
    let agent = child("Kant");
    app.clock = Clock::Fixed {
        since_start: Duration::ZERO,
        now_ms: 1_000,
    };
    children(&mut app, vec![agent.clone(), child("Plato")]);
    let first = app.window_title();
    assert_eq!(first, format!("⠋ {name}"));
    app.clock = Clock::Fixed {
        since_start: Duration::from_millis(1_100),
        now_ms: 2_000,
    };
    children(&mut app, vec![agent]);
    assert!(app.refresh_agent_clock());
    assert_ne!(app.window_title(), first);
    assert_eq!(app.window_title(), format!("⠙ {name}"));
    children(&mut app, Vec::new());
    assert!(!app.refresh_agent_clock());
    assert_eq!(app.window_title(), name);
}

#[test]
fn agent_navigation_guards_the_editor_and_restores_the_destination_draft() {
    for command in ["/agents open Hume", "/agents parent"] {
        let mut app = attached();
        let mut destination = attached();
        let source = app.session.as_ref().unwrap().id;
        let target = destination.session.as_ref().unwrap().id;
        if command == "/agents parent" {
            let child = app.session.as_mut().unwrap();
            child.parent_id = Some(target);
            child.root_id = target;
        } else {
            let child = destination.session.as_mut().unwrap();
            child.parent_id = Some(source);
            child.root_id = source;
        }
        app.drafts.insert(target, "existing draft".into());
        let (tx, mut rx) = mpsc::channel(2);
        app.editor.set_text(command).unwrap();
        for failed in [true, false] {
            press(&mut app, &tx, KeyCode::Enter);
            let Ok(Action::AgentActivity { session, draft, .. }) = rx.try_recv() else {
                panic!("expected agent navigation");
            };
            assert_eq!(session.id, source);
            assert_eq!(draft, command);
            assert!(app.switching && app.pending);
            press(&mut app, &tx, KeyCode::Char('x'));
            assert!(app.editor.is_empty());
            assert!(app.status.contains("Opening chat"));
            assert!(!app.drafts.contains_key(&source));
            if failed {
                app.update(Update::Error {
                    message: "Lookup failed".into(),
                    draft: Some(draft),
                });
                assert_eq!(app.editor.text(), command);
                assert_eq!(app.drafts[&target], "existing draft");
                assert!(!app.switching && !app.pending);
            }
        }
        app.update(Update::Status("Reconnecting…".into()));
        press(&mut app, &tx, KeyCode::Char('y'));
        assert!(app.editor.is_empty() && app.switching);
        app.update(Update::Attached {
            ephemeral: false,
            session: Box::new(destination.session.unwrap()),
            branch: destination.branch.unwrap(),
            nodes: Vec::new(),
            run: None,
            summaries: Vec::new(),
            names: Default::default(),
        });
        assert!(!app.switching && !app.pending);
        assert_eq!(app.editor.text(), "existing draft");
        assert!(rx.try_recv().is_err());
    }
}

#[test]
fn enter_on_agents_kill_cancels_the_named_child_without_submitting_input() {
    for (working, selected) in [(false, false), (true, false), (true, true)] {
        let mut app = attached();
        let parent = app.session.as_ref().unwrap().id;
        if working {
            app.update(Update::Run(Some(running(&app))));
        }
        let (tx, mut rx) = mpsc::channel(4);
        let other = child("Kant");
        let other_id = other.agent_id;
        children(&mut app, vec![child("Boltzmann"), other]);
        if selected {
            press(&mut app, &tx, KeyCode::Down);
            press(&mut app, &tx, KeyCode::Down);
            assert_eq!(app.agent_panel.selected, Some((other_id, 123)));
        }
        let command = "/agents kill Boltzmann";
        for ch in command.chars() {
            press(&mut app, &tx, KeyCode::Char(ch));
        }
        assert_eq!(app.editor.text(), command);
        press(&mut app, &tx, KeyCode::Enter);
        let Ok(Action::AgentActivity {
            session,
            action,
            draft,
            ..
        }) = rx.try_recv()
        else {
            panic!("expected agent cancellation, got {}", app.status);
        };
        assert_eq!(session.id, parent);
        let target = agents::AgentRef("Boltzmann".into());
        assert_eq!(action, agents::Action::Cancel(target));
        assert_eq!(draft, command);
        assert!(app.editor.is_empty() && app.prompt_in_transit.is_none());
        assert!(app.pending && !app.switching);
        assert!(rx.try_recv().is_err());
    }
}

#[test]
fn enter_on_agents_clear_and_history_leaves_the_active_child_alone() {
    for (command, expected) in [
        ("/agents clear", agents::Action::Clear),
        ("/agents history", agents::Action::History(None)),
    ] {
        let mut app = attached();
        let parent = app.session.as_ref().unwrap().id;
        app.update(Update::Run(Some(running(&app))));
        let agent = child("Hume");
        let id = agent.agent_id;
        children(&mut app, vec![agent]);
        let (tx, mut rx) = mpsc::channel(4);
        for ch in command.chars() {
            press(&mut app, &tx, KeyCode::Char(ch));
        }
        press(&mut app, &tx, KeyCode::Enter);
        let Ok(Action::AgentActivity {
            session,
            action,
            draft,
            ..
        }) = rx.try_recv()
        else {
            panic!("expected agent list action, got {}", app.status);
        };
        assert_eq!(session.id, parent);
        assert_eq!(action, expected);
        assert_eq!(draft, command);
        assert!(app.editor.is_empty() && app.prompt_in_transit.is_none());
        assert!(app.pending && !app.switching);
        app.update(Update::AgentNotice("Agent history".into()));
        assert_eq!(app.active_agents()[0].agent_id, id);
        assert!(rx.try_recv().is_err());
    }
}

#[test]
fn reading_agent_activity_still_allows_typing() {
    let mut app = attached();
    let (tx, mut rx) = mpsc::channel(1);
    app.editor.set_text("/agents").unwrap();
    press(&mut app, &tx, KeyCode::Enter);
    assert!(matches!(rx.try_recv(), Ok(Action::AgentActivity { .. })));
    assert!(app.pending && !app.switching);
    press(&mut app, &tx, KeyCode::Char('x'));
    app.update(Update::AgentNotice("Agent history".into()));
    assert_eq!(app.editor.text(), "x");
}

#[test]
fn an_agent_model_wait_is_distinct_from_its_total_time() {
    let (mut app, mut terminal) = fullscreen_chat(0, 110, 24);
    app.clock = Clock::Fixed {
        since_start: Duration::ZERO,
        now_ms: 1_339_000,
    };
    let (tx, _) = mpsc::channel(4);
    let mut agent = child("provision");
    agent.phase = Some(TurnPhase::WaitingForModel);
    agent.model_wait_started_at_ms = Some(1_327_000);
    children(&mut app, vec![agent.clone()]);
    for (width, height) in [(44, 9), (30, 24)] {
        let mut dock = Vec::new();
        app.push_agents(&mut dock, width, height, 1);
        let rows = dock
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rows.contains("[+] provision"), "{rows}");
        assert!(rows.contains("12s wait, 22m 18s total"), "{rows}");
        assert_eq!(
            rows.matches('(').count(),
            rows.matches(')').count(),
            "{rows}"
        );
    }
    redraw(&mut app, &mut terminal);
    press(&mut app, &tx, KeyCode::Down);
    redraw(&mut app, &mut terminal);
    let rows = screen(&terminal).join("\n");
    assert!(
        rows.contains("[-] provision · waiting for model (12s wait, 22m 18s total"),
        "{rows}"
    );
    assert!(
        rows.contains("provision · waiting for model (12s wait, 22m 18s total)"),
        "{rows}"
    );
    agent.model_wait_started_at_ms = None;
    children(&mut app, vec![agent]);
    redraw(&mut app, &mut terminal);
    let rows = screen(&terminal).join("\n");
    assert!(rows.contains("waiting for model (22m 18s total"), "{rows}");
    assert!(!rows.contains("12s wait"));
}

#[test]
fn work_ticks_turn_the_editor_logo_and_idle_parents_leave_it_to_the_child_timer() {
    use crate::app::{frame_trace::Frames, logo_timing};

    let (mut app, mut terminal) = fullscreen_chat(32, 120, 40);
    let (tx, _rx) = mpsc::channel(8);
    children(&mut app, vec![child("Kant")]);
    redraw(&mut app, &mut terminal);
    assert!(!app.logo_visible);
    assert!(app.animating_logo());
    assert!(!app.work_animates());

    app.update(Update::Run(Some(running(&app))));
    assert!(app.work_animates());
    let (_, hold) = logo_timing(Duration::ZERO);
    let (_, step) = logo_timing(hold);
    let mut frames = Frames::new(None);
    let mut dirty = false;
    for face in 1..=3 {
        app.clock = Clock::Fixed {
            since_start: hold + step * (face - 1) + Duration::from_millis(23),
            now_ms: 4_000,
        };
        assert!(app.logo_deadline(&mut frames, &mut dirty).is_none());
        assert!(!dirty);
        app.draw_tick(&tx, &mut frames, false, |app, _, _| {
            redraw(app, &mut terminal);
            Ok(())
        })
        .unwrap();
        assert_eq!(app.editor_logo_frame, face as usize);
    }
    app.update(Update::Run(None));
    assert!(!app.work_animates());
    assert!(app.animating_logo());
    assert!(app.logo_deadline(&mut frames, &mut dirty).is_some());
    assert!(!dirty);
    children(&mut app, Vec::new());
    assert!(app.logo_deadline(&mut frames, &mut dirty).is_none());
    assert!(dirty);
    assert_eq!(app.editor_logo_frame, 0);
    assert!(!app.animating_logo());
}

#[test]
fn editor_logo_turns_until_the_last_active_child_leaves() {
    use crate::app::render::LOGO_FRAMES;

    let (mut app, mut terminal) = fullscreen_chat(32, 96, 24);
    assert!(!app.logo_visible && !app.animating_logo());
    let mut waiting = child("Kant");
    waiting.state = AgentState::Waiting;
    waiting.phase = None;
    children(&mut app, vec![child("Plato"), waiting.clone()]);
    redraw(&mut app, &mut terminal);
    let front = screen(&terminal);
    assert!(!app.is_working());
    assert!(app.advance_logos(LOGO_FRAMES / 4));
    redraw(&mut app, &mut terminal);
    assert_ne!(screen(&terminal), front);

    children(&mut app, vec![waiting]);
    assert!(app.advance_logos(LOGO_FRAMES / 2));
    assert_eq!(app.editor_logo_frame, LOGO_FRAMES / 2);
    children(&mut app, vec![]);
    assert!(!app.animating_logo());
    assert!(app.advance_logos(LOGO_FRAMES / 2));
    assert_eq!(app.editor_logo_frame, 0);
    assert!(!app.advance_logos(LOGO_FRAMES / 4));
}

#[test]
fn regular_editor_only_animates_for_children_while_the_logo_is_visible() {
    use crate::app::render::LOGO_FRAMES;

    let mut app = attached();
    app.fullscreen = false;
    children(&mut app, vec![child("Kant")]);
    app.inline_document(96, 8);
    assert!(!app.is_working() && !app.logo_visible);
    assert!(app.advance_logos(LOGO_FRAMES / 4));
    app.inline_document(48, 8);
    assert!(!app.animating_logo());
    app.inline_document(96, 8);
    assert!(app.animating_logo());
    children(&mut app, vec![]);
    assert!(!app.animating_logo());
}

#[test]
fn active_children_update_while_the_parent_is_idle_or_working() {
    let (mut app, mut terminal) = fullscreen_chat(0, 96, 24);
    let (tx, mut rx) = mpsc::channel(8);
    app.clock = Clock::Fixed {
        since_start: Duration::ZERO,
        now_ms: 153_000,
    };
    let mut agents = vec![child("Gödel"), child("Kant"), child("Plato")];
    agents[0].started_at_ms = 122_000;
    children(&mut app, agents.clone());
    assert!(app.refresh_agent_clock());
    redraw(&mut app, &mut terminal);
    let rows = screen(&terminal).join("\n");
    assert!(
        rows.contains("[+] Gödel, Kant, Plato · thinking (oldest 2m 32s, local-qwen4 High)"),
        "{rows}"
    );
    assert!(!rows.contains("3 sub-agents"));

    app.update(Update::Run(Some(running(&app))));
    assert!(!app.refresh_agent_clock());
    press(&mut app, &tx, KeyCode::Down);
    agents[1].phase = Some(TurnPhase::ExecutingTool);
    agents[2].phase = None;
    agents[2].state = AgentState::Waiting;
    children(&mut app, agents);
    redraw(&mut app, &mut terminal);
    let rows = screen(&terminal).join("\n");
    for label in [
        "[-] Gödel, Kant, Plato · working (oldest 2m 32s, local-qwen4 High)",
        "› Gödel · thinking (31s total)",
        "Kant · running a tool (2m 32s total)",
        "Plato · waiting (2m 32s total)",
    ] {
        assert!(rows.contains(label), "missing {label} in {rows}");
    }
    press(&mut app, &tx, KeyCode::Esc);
    assert!(app.agent_panel.focus.is_none());
    assert!(app.is_working());
    assert!(rx.try_recv().is_err());
    app.update(Update::Run(None));
    children(&mut app, Vec::new());
    assert!(!app.refresh_agent_clock());
    redraw(&mut app, &mut terminal);
    assert!(!screen(&terminal).join("\n").contains("sub-agent"));
}

#[test]
fn live_summary_counts_distinct_model_effort_pairs_and_follows_completion() {
    let (mut app, mut terminal) = fullscreen_chat(0, 120, 24);
    app.clock = Clock::Fixed {
        since_start: Duration::ZERO,
        now_ms: 1_384_000,
    };
    let mut agents = vec![child("Plato"), child("Kant"), child("Hume"), child("Locke")];
    for agent in &mut agents {
        agent.model = Some("codex/gpt-6.3-astra".into());
    }
    agents[1].model = Some("claude/claude-fable-5-5".into());
    agents[1].effort = Some("max".into());
    agents[3].effort = Some("low".into());
    agents[2].phase = Some(TurnPhase::ExecutingTool);
    children(&mut app, agents.clone());
    redraw(&mut app, &mut terminal);
    let rows = screen(&terminal).join("\n");
    assert!(
        rows.contains(
            "4 sub-agents working (oldest 23m 03s, 2x 6.3 Astra High, Fable 5.5 Max, 6.3 Astra Low)"
        ),
        "{rows}"
    );
    let mut dock = Vec::new();
    app.push_agents(&mut dock, 43, 24, 1);
    assert!(dock.iter().all(|line| line.width() <= 43));
    let wrapped = dock
        .iter()
        .map(|line| line.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    for label in ["2x 6.3 Astra High", "Fable 5.5 Max", "6.3 Astra Low)"] {
        assert!(wrapped.contains(label), "{wrapped}");
    }
    children(&mut app, vec![agents.remove(1)]);
    redraw(&mut app, &mut terminal);
    let rows = screen(&terminal).join("\n");
    assert!(
        rows.contains("Kant · thinking (23m 03s total, Fable 5.5 Max)"),
        "{rows}"
    );
    assert!(!rows.contains("Astra"));
}

#[test]
fn child_windows_group_with_model_and_effort_without_inventing_missing_sizes() {
    let mut agents = [
        Some(262_144),
        Some(726_400),
        Some(262_144),
        None,
        Some(262_144),
        Some(262_144),
        Some(0),
    ]
    .map(|context_tokens| ActiveAgent {
        model: Some("codex/gpt-6.3-astra".into()),
        context_tokens,
        ..child("Scan")
    });
    agents[4].effort = Some("low".into());
    agents[5].model = Some("local-qwen4".into());
    assert_eq!(
        label::headings(&grouped(&agents), &[]),
        [
            "2x 6.3 Astra High 256K",
            "6.3 Astra High 726.4k",
            "2x 6.3 Astra High",
            "6.3 Astra Low 256K",
            "local-qwen4 High 256K"
        ]
    );
}

#[test]
fn child_windows_with_the_same_short_label_show_exact_sizes() {
    let agents = [726_400, 726_449, 262_144, 256_000].map(|tokens| ActiveAgent {
        context_tokens: Some(tokens),
        ..child("Review")
    });
    assert_eq!(
        label::headings(&grouped(&agents), &[]),
        [
            "local-qwen4 High 726400",
            "local-qwen4 High 726449",
            // Exact multiples of 1024 already have distinct labels.
            "local-qwen4 High 256K",
            "local-qwen4 High 250K"
        ]
    );
}

#[test]
fn changing_a_child_window_regroups_the_panel_without_changing_the_target() {
    let (mut app, mut terminal) = fullscreen_chat(0, 128, 24);
    let (tx, mut rx) = mpsc::channel(4);
    let mut agents = vec![child("Plato"), child("Kant"), child("Hume")];
    agents[0].context_tokens = Some(262_144);
    agents[1].context_tokens = Some(726_400);
    agents[2].context_tokens = Some(262_144);
    let target = agents[2].agent_id;
    children(&mut app, agents.clone());
    redraw(&mut app, &mut terminal);
    let rows = screen(&terminal).join("\n");
    assert!(rows.contains("[+] Plato, Hume, Kant · thinking"), "{rows}");
    assert!(
        rows.contains("2x local-qwen4 High 256K, local-qwen4 High 726.4k)"),
        "{rows}"
    );

    press(&mut app, &tx, KeyCode::Down);
    press(&mut app, &tx, KeyCode::Down);
    assert_eq!(app.agent_panel.focus, Some(target));
    agents[2].context_tokens = Some(726_400);
    children(&mut app, agents);
    redraw(&mut app, &mut terminal);
    let rows = screen(&terminal);
    assert!(
        rows.iter()
            .any(|line| line.contains("[-] Plato, Kant, Hume · thinking"))
    );
    let selected = rows
        .iter()
        .position(|line| line.contains("› Hume"))
        .unwrap();
    assert_eq!(rows[selected - 2].trim(), "2x local-qwen4 High 726.4k");
    assert!(rows[selected - 1].contains("Kant ·"));
    assert!(
        matches!(app.agent_target_at(4, selected as u16), Some(Target::Chat(id)) if id == target)
    );

    let mut dock = Vec::new();
    app.push_agents(&mut dock, 36, 10, 1);
    assert!(dock.iter().all(|line| line.width() <= 36));
    assert!(
        dock.last()
            .unwrap()
            .to_string()
            .contains("› Hume · esc cancel · left close")
    );
    press(&mut app, &tx, KeyCode::Enter);
    assert!(matches!(rx.try_recv(), Ok(Action::AttachAgent(id)) if id == target));
}

#[test]
fn matching_catalog_names_do_not_merge_separate_routes() {
    let agents: Vec<_> = ["first", "second"]
        .map(|id| {
            let mut child = child("Socrates");
            child.model = Some(id.into());
            child
        })
        .into();
    let catalog = ["first", "second"].map(|id| quip_types::ChatModel {
        id: id.into(),
        name: "Identical".into(),
        ..Default::default()
    });
    assert_eq!(
        label::headings(&grouped(&agents), &catalog),
        ["Identical High [first]", "Identical High [second]"]
    );
}

#[test]
fn grouped_navigation_follows_the_names_including_after_an_effort_change() {
    let (mut app, mut terminal) = fullscreen_chat(0, 120, 27);
    let (tx, mut rx) = mpsc::channel(8);
    let mut agents = vec![child("Plato"), child("Kant"), child("Hume"), child("Locke")];
    agents[1].model = Some("claude/claude-fable-5-5".into());
    agents[1].effort = Some("max".into());
    agents[3].effort = Some("low".into());
    children(&mut app, agents.clone());
    press(&mut app, &tx, KeyCode::Down);
    press(&mut app, &tx, KeyCode::Down);
    redraw(&mut app, &mut terminal);
    let rows = screen(&terminal);
    let table = rows
        .iter()
        .skip_while(|row| !row.contains("[-]"))
        .skip(1)
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");
    let mut lines = table.lines().map(str::trim);
    for label in [
        "2x local-qwen4 High",
        "Plato ·",
        "› Hume ·",
        "Fable 5.5 Max",
        "Kant ·",
        "local-qwen4 Low",
        "Locke ·",
    ] {
        assert!(
            lines.next().is_some_and(|line| line.starts_with(label)),
            "{table}"
        );
    }
    press(&mut app, &tx, KeyCode::Down);
    assert_eq!(app.agent_panel.focus, Some(agents[1].agent_id));
    press(&mut app, &tx, KeyCode::Up);
    agents[2].effort = Some("low".into());
    children(&mut app, agents.clone());
    let mut dock = Vec::new();
    app.push_agents(&mut dock, 78, 11, 1);
    let lines = dock
        .iter()
        .map(|row| row.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(lines.contains("2x local-qwen4 Low\n › Hume"), "{lines}");
    press(&mut app, &tx, KeyCode::Enter);
    assert!(matches!(rx.try_recv(), Ok(Action::AttachAgent(id)) if id == agents[2].agent_id));
}

#[test]
fn selection_follows_the_child_and_never_opens_a_replacement() {
    let (mut app, mut terminal) = fullscreen_chat(0, 64, 14);
    let (tx, mut rx) = mpsc::channel(8);
    let mut agents: Vec<_> = (0..10).map(|i| child(&format!("Worker {i}"))).collect();
    children(&mut app, agents.clone());
    for _ in 0..10 {
        press(&mut app, &tx, KeyCode::Down);
    }
    redraw(&mut app, &mut terminal);
    assert!(screen(&terminal).join("\n").contains("› Worker 9"));
    agents.rotate_right(1);
    children(&mut app, agents.clone());
    assert_eq!(app.agent_panel.focus, Some(agents[0].agent_id));
    agents.remove(0);
    children(&mut app, agents);
    press(&mut app, &tx, KeyCode::Enter);
    assert!(rx.try_recv().is_err());
    assert!(app.agent_panel.focus.is_none());
    assert!(app.status.contains("no longer active"));
}

#[test]
fn configurable_focus_yields_to_a_draft_and_returns_to_typing() {
    let (mut app, mut terminal) = fullscreen_chat(0, 96, 24);
    let (tx, mut rx) = mpsc::channel(8);
    app.set_keymap(crate::keymap::Keymap::test_bindings(&[(
        AppAgentsFocus,
        "f4",
    )]));
    children(&mut app, vec![child("Merleau-Ponty")]);
    redraw(&mut app, &mut terminal);
    assert!(screen(&terminal).join("\n").contains("f4 to view"));
    press(&mut app, &tx, KeyCode::Down);
    assert!(app.agent_panel.focus.is_none());
    press(&mut app, &tx, KeyCode::F(4));
    assert!(app.agent_panel.focus.is_some());
    press(&mut app, &tx, KeyCode::Up);
    assert!(app.agent_panel.focus.is_none());
    press(&mut app, &tx, KeyCode::F(4));
    press(&mut app, &tx, KeyCode::Char('x'));
    press(&mut app, &tx, KeyCode::F(4));
    assert!(app.agent_panel.focus.is_none());
    assert_eq!(app.editor.text(), "x");
    assert!(rx.try_recv().is_err());
}

#[test]
fn click_to_expand_open_child_and_return_preserves_parent_draft() {
    let (mut app, mut terminal) = fullscreen_chat(2, 96, 24);
    let (tx, mut rx) = mpsc::channel(8);
    let parent = app.session.clone().unwrap();
    let branch = app.branch.clone().unwrap();
    let nodes = app.nodes.clone();
    let agent = child("Hume");
    let id = agent.agent_id;
    let parent_run = running(&app);
    app.update(Update::Run(Some(parent_run.clone())));
    app.editor.set_text("save this draft").unwrap();
    children(&mut app, vec![agent]);
    let mut click = |app: &mut App, text: &str| {
        redraw(app, &mut terminal);
        let rows = screen(&terminal);
        let row = rows
            .iter()
            .position(|row| row.contains(text))
            .unwrap_or_else(|| panic!("missing {text} in {}", rows.join("\n")));
        assert!(app.agent_hit_at(4, row as u16));
        assert!(!app.agent_hit_at(95, row as u16));
        app.event(
            wheel(MouseEventKind::Down(MouseButton::Left), 4, row as u16),
            &tx,
        );
    };
    click(&mut app, "[+] Hume");
    click(&mut app, "[-] Hume");
    assert!(app.agent_panel.focus.is_none());
    click(&mut app, "[+] Hume");
    click(&mut app, "› Hume");
    assert!(matches!(rx.try_recv(), Ok(Action::AttachAgent(target)) if target == id));
    assert_eq!(app.drafts[&parent.id], "save this draft");
    let mut session = parent.clone();
    session.id = id;
    session.parent_id = Some(parent.id);
    session.name = "Hume".into();
    session.active_branch = BranchId::new();
    let mut child_branch = branch.clone();
    child_branch.id = session.active_branch;
    child_branch.session_id = id;
    app.update(Update::Attached {
        ephemeral: false,
        session: Box::new(session),
        branch: child_branch,
        nodes: Vec::new(),
        run: None,
        summaries: Vec::new(),
        names: Default::default(),
    });
    app.update(Update::Run(Some(running(&app))));
    redraw(&mut app, &mut terminal);
    assert!(screen(&terminal).join("\n").contains("Parent chat"));
    assert_eq!(app.agent_panel.focus, Some(parent.id));
    assert!(app.editor.is_empty());
    press(&mut app, &tx, KeyCode::Esc);
    assert!(rx.try_recv().is_err());
    assert!(app.agent_panel.focus.is_none());
    press(&mut app, &tx, KeyCode::Down);
    press(&mut app, &tx, KeyCode::Enter);
    assert!(matches!(rx.try_recv(), Ok(Action::AttachAgent(target)) if target == parent.id));
    app.update(Update::Attached {
        ephemeral: false,
        session: Box::new(parent),
        branch,
        nodes,
        run: Some(parent_run),
        summaries: Vec::new(),
        names: Default::default(),
    });
    assert_eq!(app.editor.text(), "save this draft");
    assert!(app.agent_panel.focus.is_none());
    assert!(rx.try_recv().is_err());
}

#[test]
fn focused_agents_show_the_rebound_interrupt_only_after_closing() {
    let (mut app, mut terminal) = fullscreen_chat(0, 120, 32);
    let (tx, mut rx) = mpsc::channel(4);
    app.set_keymap(crate::keymap::Keymap::test_bindings(&[(
        AppInterrupt,
        "f2",
    )]));
    app.update(Update::Run(Some(running(&app))));
    children(&mut app, vec![child("Hume")]);
    press(&mut app, &tx, KeyCode::Down);
    redraw(&mut app, &mut terminal);
    let rows = screen(&terminal).join("\n");
    assert!(rows.contains("ctrl+d to close"));
    assert!(!rows.contains("f2 to interrupt"));
    press(&mut app, &tx, KeyCode::F(2));
    redraw(&mut app, &mut terminal);
    assert!(screen(&terminal).join("\n").contains("f2 to interrupt"));
    assert!(rx.try_recv().is_err());
}

#[test]
fn escape_cancels_only_the_explicit_selection_even_after_reordering() {
    let (mut app, mut terminal) = fullscreen_chat(0, 112, 24);
    let (tx, mut rx) = mpsc::channel(4);
    let session = app.session.as_ref().unwrap().id;
    let mut agents = vec![child("Plato"), child("Kant")];
    let target = agents[1].agent_id;
    children(&mut app, agents.clone());
    app.update(Update::Run(Some(running(&app))));
    press(&mut app, &tx, KeyCode::Down);
    press(&mut app, &tx, KeyCode::Down);
    agents.reverse();
    children(&mut app, agents);
    redraw(&mut app, &mut terminal);
    let rows = screen(&terminal).join("\n");
    assert!(rows.contains("esc cancel Kant · left close"), "{rows}");
    press(&mut app, &tx, KeyCode::Esc);
    let Ok(Action::CancelAgents {
        session_id,
        assignments,
    }) = rx.try_recv()
    else {
        panic!("expected a single agent cancellation");
    };
    assert_eq!(session_id, session);
    assert_eq!(assignments, [(target, 123)]);
    assert!(app.is_working() && app.agent_panel.focus.is_none());
    assert!(rx.try_recv().is_err());
}

#[test]
fn another_down_selects_the_only_child_and_left_closes_without_cancelling() {
    let mut app = attached();
    let (tx, mut rx) = mpsc::channel(4);
    let agent = child("Turing");
    let id = agent.agent_id;
    children(&mut app, vec![agent]);
    app.set_keymap(crate::keymap::Keymap::test_bindings(&[
        (AppInterrupt, "f2"),
        (TuiEditorCursorLeft, "f3"),
    ]));
    for exit in [KeyCode::F(3), KeyCode::F(2)] {
        press(&mut app, &tx, KeyCode::Down);
        let mut repeated = key(KeyCode::Down, KeyModifiers::NONE);
        repeated.kind = KeyEventKind::Repeat;
        assert!(!app.key(repeated, &tx));
        assert!(app.agent_panel.selected.is_none());
        press(&mut app, &tx, KeyCode::Down);
        let mut dock = Vec::new();
        app.push_agents(&mut dock, 36, 12, 1);
        let row = dock.last().unwrap().to_string();
        assert!(row.contains("Turing · f2 cancel · f3 close"), "{row}");
        let mut held = key(KeyCode::F(2), KeyModifiers::NONE);
        held.kind = KeyEventKind::Repeat;
        assert!(!app.key(held, &tx));
        assert!(rx.try_recv().is_err());
        press(&mut app, &tx, exit);
        assert!(app.agent_panel.focus.is_none());
        if exit == KeyCode::F(3) {
            assert!(rx.try_recv().is_err());
        }
    }
    assert!(matches!(
        rx.try_recv(),
        Ok(Action::CancelAgents { assignments, .. }) if assignments == [(id, 123)]
    ));
}

#[test]
fn escape_consumes_expired_or_unverified_selections_without_interrupting_the_parent() {
    let mut app = attached();
    let (tx, mut rx) = mpsc::channel(4);
    app.update(Update::Run(Some(running(&app))));
    let first = child("Plato");
    for replacement in [
        vec![],
        vec![child("Kant")],
        vec![ActiveAgent {
            assignment_event: Some(124),
            ..first.clone()
        }],
        vec![ActiveAgent {
            assignment_event: None,
            ..first.clone()
        }],
    ] {
        children(&mut app, vec![first.clone()]);
        press(&mut app, &tx, KeyCode::Down);
        press(&mut app, &tx, KeyCode::Down);
        children(&mut app, replacement);
        press(&mut app, &tx, KeyCode::Esc);
        assert!(app.is_working() && app.agent_panel.focus.is_none());
        assert!(rx.try_recv().is_err());
    }
}

#[test]
fn live_panel_names_up_to_three_children_and_switches_to_a_count_at_four() {
    let mut app = attached();
    let mut agents = [child("Scan"), child("Build"), child("Audit"), child("Ship")];
    agents[1].effort = Some("low".into());
    for (n, label) in [
        (1, "[+] Scan · thinking"),
        (2, "[+] Scan, Build · thinking"),
        (3, "[+] Scan, Audit, Build · thinking"),
        (4, "[+] 4 sub-agents thinking"),
        (3, "[+] Scan, Audit, Build · thinking"),
    ] {
        children(&mut app, agents[..n].to_vec());
        let mut dock = Vec::new();
        app.push_agents(&mut dock, 120, 25, 1);
        let summary = dock[0].to_string();
        assert!(summary.contains(label), "{summary}");
        assert_eq!(summary.contains("Scan"), n <= 3);
    }
}

#[test]
fn compact_names_share_space_safely_and_fall_back_to_a_short_id() {
    let mut app = attached();
    let unnamed = child("  ");
    let id = agents::short(unnamed.agent_id);
    children(&mut app, vec![child("漢字\nscan"), child("X"), unnamed]);
    let mut dock = Vec::new();
    app.push_agents(&mut dock, 96, 24, 1);
    assert!(
        dock[0]
            .to_string()
            .contains(&format!("[+] 漢字 scan, X, {id}"))
    );
    children(
        &mut app,
        vec![
            child("漢字 review and verify"),
            child("X"),
            child("Check every result"),
        ],
    );
    for width in 1..=60 {
        let mut dock = Vec::new();
        app.push_agents(&mut dock, width, 9, 1);
        let line = dock[0].to_string();
        assert!(
            dock.iter().all(|row| row.width() <= usize::from(width)),
            "{width} {line}"
        );
        if width >= 30 {
            assert!(
                line.contains("漢字") && line.contains(", X, Check"),
                "{width} {line}"
            );
        }
    }
}

#[test]
fn matching_mailbox_supplies_missing_wait_names_without_overriding_the_launch_name() {
    use quip_types::{ContentBlock, ConversationNode, Message, NodeId, NodePayload, Role};
    let (mut app, mut terminal) = fullscreen_chat(0, 100, 28);
    let agent = child("Pascal");
    let id = agent.agent_id;
    let branch = app.branch.clone().unwrap();
    let mut call = Message::text(Role::Assistant, "");
    call.content = vec![ContentBlock::ToolCall {
        call_id: "wait".into(),
        name: "agent_wait".into(),
        arguments: serde_json::json!({"kind":"child","agent_id":id}),
        item: None,
    }];
    let mut receipt = Message::text(Role::Tool, r#"{"waiting":true}"#);
    receipt.tool_call_id = Some("wait".into());
    let nodes: Vec<_> = [call, receipt]
        .into_iter()
        .map(|message| ConversationNode {
            id: NodeId::new(),
            session_id: branch.session_id,
            branch_id: branch.id,
            parent: None,
            payload: NodePayload::Message(message),
            created_at: 1,
            step_ms: None,
        })
        .collect();
    let history = |names| Update::History {
        branch: branch.clone(),
        nodes: nodes.clone(),
        older: false,
        summaries: Vec::new(),
        names,
    };
    app.update(history(Default::default()));
    app.update(Update::MailboxSummary {
        session_id: SessionId::new(),
        summary: Some(Box::new(MailboxSummary {
            active_agents: vec![agent.clone()],
            ..Default::default()
        })),
    });
    redraw(&mut app, &mut terminal);
    let rows = screen(&terminal).join("\n");
    assert!(
        rows.contains("Wait for agent ") && !rows.contains("Pascal"),
        "{rows}"
    );
    children(&mut app, vec![agent.clone()]);
    redraw(&mut app, &mut terminal);
    assert!(screen(&terminal).join("\n").contains("Wait for Pascal"));
    app.update(history(Default::default()));
    children(&mut app, vec![]);
    app.update(history(Default::default()));
    redraw(&mut app, &mut terminal);
    assert!(screen(&terminal).join("\n").contains("Wait for Pascal"));
    app.update(history([(id, "Builder".into())].into()));
    children(&mut app, vec![agent]);
    children(&mut app, vec![]);
    app.update(history(Default::default()));
    redraw(&mut app, &mut terminal);
    assert!(screen(&terminal).join("\n").contains("Wait for Builder"));
}

#[test]
fn child_chat_footer_keeps_its_name_visible_ahead_of_long_paths() {
    let (mut app, mut terminal) = fullscreen_chat(0, 44, 20);
    let child = app.session.as_mut().unwrap();
    child.parent_id = Some(SessionId::new());
    child.name = "Turing".into();
    child.cwd = "/workspace".repeat(20);
    redraw(&mut app, &mut terminal);
    let rows = screen(&terminal).join("\n");
    assert!(rows.contains("Turing • /workspace"), "{rows}");
}
