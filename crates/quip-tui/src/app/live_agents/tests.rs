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
        name: name.into(),
        model: Some("local-qwen4".into()),
        effort: Some("high".into()),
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
    redraw(&mut app, &mut terminal);
    press(&mut app, &tx, KeyCode::Down);
    redraw(&mut app, &mut terminal);
    let rows = screen(&terminal).join("\n");
    assert!(
        rows.contains("1 sub-agent waiting for model (12s wait, 22m 18s total"),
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
        rows.contains("[+] 3 sub-agents thinking (oldest 2m 32s, local-qwen4 High)"),
        "{rows}"
    );
    assert!(!rows.contains("Gödel"));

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
        "[-] 3 sub-agents working (oldest 2m 32s, local-qwen4 High)",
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
        rows.contains("1 sub-agent thinking (23m 03s total, Fable 5.5 Max)"),
        "{rows}"
    );
    assert!(!rows.contains("Astra"));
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
        app.event(
            wheel(MouseEventKind::Down(MouseButton::Left), 4, row as u16),
            &tx,
        );
    };
    click(&mut app, "[+] 1 sub-agent");
    click(&mut app, "[-] 1 sub-agent");
    assert!(app.agent_panel.focus.is_none());
    click(&mut app, "[+] 1 sub-agent");
    click(&mut app, "Hume");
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
