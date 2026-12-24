use super::*;
use crate::{
    app::{
        frame_trace::Frames,
        tests::{attached, chat_model_update, drawn_screen, key, model_state, running},
    },
    network::Update,
};
use crossterm::event::{Event, KeyCode, KeyModifiers};
use quip_types::{ChatModelChange, GoalCard, GoalId, GoalStatusKind, ModelContext, RunState};

const REQUESTED: u64 = 524_288;
const SUGGESTED: u64 = 245_731;
const SMALLER: u64 = 131_072;

fn blocked(automatic: bool) -> App {
    let mut app = attached();
    let mut state = model_state(&app);
    state.models[0].local = Some(Default::default());
    state.preferences.context_tokens = (!automatic).then_some(REQUESTED);
    state.context_choices = vec![65_536, SMALLER, SUGGESTED, 1_048_576];
    state.models[0].context = Some(ModelContext {
        choices: state.context_choices.clone(),
        default: SUGGESTED,
        reason: String::new(),
    });
    state.display.context_tokens = SUGGESTED;
    let mut run = running(&app);
    run.state = RunState::Blocked;
    run.reason = Some(
        ContextReduction {
            model: state.display.model.clone(),
            requested: REQUESTED,
            suggested: SUGGESTED,
            revision: state.preferences.revision,
        }
        .reason(),
    );
    app.update(Update::Run(Some(run)));
    chat_model_update(&mut app, &state, None);
    app.update(Update::GoalCard {
        session_id: state.session_id,
        goal: None,
    });
    app
}

fn draw(app: &mut App) -> String {
    let (tx, _rx) = mpsc::channel(16);
    let mut text = String::new();
    app.draw_tick(&tx, &mut Frames::new(None), true, |app, _, _| {
        text = drawn_screen(app, 90, 24);
        Ok(())
    })
    .unwrap();
    text
}

fn press(app: &mut App, code: KeyCode, tx: &mpsc::Sender<Action>) {
    assert!(!app.key(key(code, KeyModifiers::NONE), tx));
}

fn confirm(app: &mut App, tx: &mpsc::Sender<Action>, rx: &mut mpsc::Receiver<Action>) -> Decision {
    assert!(draw(app).contains("→ No"));
    press(app, KeyCode::Up, tx);
    assert!(draw(app).contains("→ Yes"));
    press(app, KeyCode::Enter, tx);
    let Action::ReduceContext(decision) = rx.try_recv().unwrap() else {
        panic!("expected context edit")
    };
    *decision
}

fn saved(app: &App, tokens: u64) -> Box<ChatModelState> {
    let mut state = app.models.state().unwrap().clone();
    state.preferences.revision += 1;
    state.preferences.context_tokens = (tokens != SUGGESTED).then_some(tokens);
    state.display.context_tokens = tokens;
    Box::new(state)
}

#[test]
fn no_escape_and_typing_never_change_the_held_turn_or_its_window() {
    for code in [
        KeyCode::Enter,
        KeyCode::Esc,
        KeyCode::Char('j'),
        KeyCode::Char('y'),
    ] {
        let mut app = blocked(false);
        let run = app.run.clone();
        let (tx, mut rx) = mpsc::channel(4);
        let rows = draw(&mut app);
        for label in ["524,288", "245,731", "compact", "Yes", "→ No", "Other"] {
            assert!(rows.contains(label), "{rows}");
        }
        press(&mut app, code, &tx);
        assert!(!draw(&mut app).contains("Reduce context"));
        if let KeyCode::Char(c) = code {
            assert_eq!(app.editor.text(), c.to_string());
        }
        assert_eq!(app.run, run);
        assert_eq!(
            app.models.state().unwrap().preferences.context_tokens,
            Some(REQUESTED)
        );
        assert!(rx.try_recv().is_err());
    }
    let mut app = blocked(true);
    let (tx, mut rx) = mpsc::channel(4);
    app.editor.set_text("writing").unwrap();
    assert!(!draw(&mut app).contains("Reduce context"));
    app.editor.clear();
    assert!(draw(&mut app).contains("Reduce context"));
    app.event(Event::Paste("draft".into()), &tx);
    assert_eq!(app.editor.text(), "draft");
    assert!(rx.try_recv().is_err());
}

#[test]
fn yes_waits_for_the_exact_receipt_then_resumes_once_even_for_auto() {
    for automatic in [false, true] {
        let mut app = blocked(automatic);
        let (tx, mut rx) = mpsc::channel(16);
        let decision = confirm(&mut app, &tx, &mut rx);
        assert_eq!(decision.change(), ChatModelChange::Context(Some(SUGGESTED)));
        let state = saved(&app, SUGGESTED);
        chat_model_update(&mut app, &state, None);
        app.worker_update(
            Update::ReducedContext {
                request: CommandId::new(),
                result: Ok(state.clone()),
            },
            &tx,
        );
        assert!(app.model_changes_pending());
        let reply = || Update::ReducedContext {
            request: decision.request,
            result: Ok(state.clone()),
        };
        app.worker_update(reply(), &tx);
        app.worker_update(reply(), &tx);
        let actions: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok())
            .filter_map(|event| match event {
                Action::Resume(run) => Some(run),
                Action::Goal { .. } | Action::ReduceContext(_) => {
                    panic!("unexpected extra command")
                }
                _ => None,
            })
            .collect();
        assert_eq!(actions, vec![app.run.clone().unwrap()]);
        assert!(app.pending && !app.model_changes_pending());
    }
}

#[test]
fn other_shows_only_live_smaller_ticks_and_preserves_the_goal_lease() {
    let mut app = blocked(false);
    let (tx, mut rx) = mpsc::channel(8);
    let id = GoalId::new();
    app.goal = Some(GoalCard {
        id: Some(id),
        status: GoalStatusKind::Blocked,
        objective: "Check".into(),
        blocked_on: None,
    });
    draw(&mut app);
    press(&mut app, KeyCode::Down, &tx);
    assert!(draw(&mut app).contains("→ Other"));
    press(&mut app, KeyCode::Enter, &tx);
    let rows = draw(&mut app);
    assert!(
        rows.contains("●245,731") && !rows.contains("1,048,576"),
        "{rows}"
    );
    press(&mut app, KeyCode::Left, &tx);
    // Buffered Enter cannot confirm a value before the user sees it.
    press(&mut app, KeyCode::Enter, &tx);
    assert!(rx.try_recv().is_err());
    assert!(draw(&mut app).contains("●131,072"));
    press(&mut app, KeyCode::Enter, &tx);
    let Action::ReduceContext(decision) = rx.try_recv().unwrap() else {
        panic!("expected context edit")
    };
    assert_eq!(decision.change(), ChatModelChange::Context(Some(SMALLER)));
    app.worker_update(
        Update::ReducedContext {
            request: decision.request,
            result: Ok(saved(&app, SMALLER)),
        },
        &tx,
    );
    let Action::Goal {
        action: goal::Action::Change(Some(owner), goal::Change::ResumeRun(lease)),
        ..
    } = rx.try_recv().unwrap()
    else {
        panic!("expected a lease-checked resume")
    };
    assert_eq!((owner, lease), (id, decision.offer.lease));
}

#[test]
fn stale_receipts_lost_replies_and_changed_chats_never_resume() {
    for case in 0..7 {
        let mut app = blocked(true);
        let (tx, mut rx) = mpsc::channel(16);
        let decision = confirm(&mut app, &tx, &mut rx);
        let mut state = saved(&app, SUGGESTED);
        match case {
            0 => app.run.as_mut().unwrap().epoch += 1,
            1 => app = attached(),
            2 => state.preferences.revision += 1,
            3 => state.display.model = "qwen-standard".into(),
            4 => state.display.context_tokens = SMALLER,
            5 => state.context_choices.retain(|&n| n != SUGGESTED),
            _ => chat_model_update(&mut app, &state, None),
        }
        let result = if case == 6 {
            Err("lost reply".into())
        } else {
            Ok(state)
        };
        app.worker_update(
            Update::ReducedContext {
                request: decision.request,
                result,
            },
            &tx,
        );
        assert!(!app.pending && !app.model_changes_pending(), "{case}");
        assert!(
            !std::iter::from_fn(|| rx.try_recv().ok()).any(|action| matches!(
                action,
                Action::Goal { .. } | Action::Resume(_) | Action::ReduceContext(_)
            )),
            "{case}"
        );
    }
}

#[test]
fn partial_capacity_changes_refresh_the_slider_and_reset_confirmation() {
    let mut app = blocked(true);
    let (tx, mut rx) = mpsc::channel(8);
    let mut state = app.models.state().unwrap().clone();
    draw(&mut app);
    press(&mut app, KeyCode::Up, &tx);
    assert!(draw(&mut app).contains("→ Yes"));
    for (limit, expected) in [(262_144, "262,144"), (140_003, "140,003")] {
        state.context_choices = vec![65_536, SMALLER, limit];
        if limit > SUGGESTED {
            state.context_choices.insert(2, SUGGESTED);
        }
        let context = state.models[0].context.as_mut().unwrap();
        context.choices = state.context_choices.clone();
        context.default = SMALLER;
        state.display.context_tokens = SMALLER;
        chat_model_update(&mut app, &state, None);
        let screen = draw(&mut app);
        assert!(
            screen.contains("→ No") && screen.contains(expected),
            "{screen}"
        );
        press(&mut app, KeyCode::Down, &tx);
        draw(&mut app);
        press(&mut app, KeyCode::Enter, &tx);
        assert!(draw(&mut app).contains(expected));
    }
    assert!(rx.try_recv().is_err());
}

#[test]
fn only_a_visible_current_choice_can_be_accepted() {
    let mut app = blocked(true);
    let (tx, mut rx) = mpsc::channel(8);
    draw(&mut app);
    press(&mut app, KeyCode::Up, &tx);
    draw(&mut app);
    app.event(Event::FocusLost, &tx);
    press(&mut app, KeyCode::Enter, &tx);
    app.event(Event::FocusGained, &tx);
    press(&mut app, KeyCode::Enter, &tx);
    assert!(draw(&mut app).contains("→ Yes"));
    app.event(Event::Resize(20, 4), &tx);
    press(&mut app, KeyCode::Enter, &tx);
    assert!(rx.try_recv().is_err());
    draw(&mut app);
    let mut state = app.models.state().unwrap().clone();
    state.preferences.revision += 1;
    chat_model_update(&mut app, &state, None);
    press(&mut app, KeyCode::Enter, &tx);
    assert!(!draw(&mut app).contains("Reduce context"));
    assert!(rx.try_recv().is_err());
}

#[test]
fn reattaching_discards_the_previous_answer_and_waits_for_current_rows() {
    let mut app = blocked(false);
    let (tx, mut rx) = mpsc::channel(8);
    let old = confirm(&mut app, &tx, &mut rx);
    let state = app.models.state().unwrap().clone();
    let after = saved(&app, SUGGESTED);
    app.update(Update::Attached {
        ephemeral: false,
        session: Box::new(app.session.clone().unwrap()),
        branch: app.branch.clone().unwrap(),
        nodes: Vec::new(),
        run: app.run.clone(),
        summaries: Vec::new(),
        names: Default::default(),
    });
    assert!(!draw(&mut app).contains("Reduce context"));
    chat_model_update(&mut app, &state, None);
    assert!(!draw(&mut app).contains("Reduce context"));
    app.update(Update::GoalCard {
        session_id: state.session_id,
        goal: None,
    });
    assert!(draw(&mut app).contains("→ No"));
    app.worker_update(
        Update::ReducedContext {
            request: old.request,
            result: Ok(after),
        },
        &tx,
    );
    assert!(!app.pending);
    assert!(
        !std::iter::from_fn(|| rx.try_recv().ok())
            .any(|action| matches!(action, Action::Resume(_) | Action::Goal { .. }))
    );
}

#[test]
fn gent_resume_keeps_the_keyboard_until_a_delayed_context_offer_can_show() {
    let mut app = blocked(false);
    let (tx, mut rx) = mpsc::channel(4);
    app.gent.handed_off(true);
    app.gent.require_resume();
    assert!(draw(&mut app).contains("Waiting for input"));
    assert!(!app.reduction_open());
    app.gent.check_idle(app.gent.deadline().unwrap(), true);
    let rows = draw(&mut app);
    assert!(rows.contains("Esc to resume"));
    assert!(!rows.contains("Reduce context"));
    app.event(Event::Key(key(KeyCode::Esc, KeyModifiers::NONE)), &tx);
    assert!(app.gent.needs_probe());
    assert!(!app.reduction_open());
    app.gent.check_idle(app.gent.deadline().unwrap(), true);
    assert!(draw(&mut app).contains("Reduce context"));
    assert!(!app.gent.busy());
    assert!(app.reduction_open());
    assert!(rx.try_recv().is_err());
}
