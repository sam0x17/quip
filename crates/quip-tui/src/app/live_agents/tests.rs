use super::*;
use crate::app::{
    Update,
    render::Clock,
    tests::{fullscreen_chat, key, redraw, running, screen, wheel},
};
use crossterm::event::{KeyCode, KeyModifiers};
use quip_types::{AgentState, BranchId, MailboxSummary, RunId};
use std::time::Duration;

fn child(name: &str) -> ActiveAgent {
    ActiveAgent {
        agent_id: SessionId::new(),
        name: name.into(),
        model: Some("local-qwen4".into()),
        run_id: Some(RunId::new()),
        started_at_ms: 1_000,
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
fn active_children_update_while_the_parent_is_idle_or_working() {
    let (mut app, mut terminal) = fullscreen_chat(0, 96, 24);
    let (tx, mut rx) = mpsc::channel(8);
    app.clock = Clock::Fixed {
        since_start: Duration::ZERO,
        now_ms: 153_000,
    };
    let mut agents = vec![child("Hypatia"), child("Kant"), child("Plato")];
    agents[0].started_at_ms = 122_000;
    children(&mut app, agents.clone());
    assert!(app.refresh_agent_clock());
    redraw(&mut app, &mut terminal);
    let rows = screen(&terminal).join("\n");
    assert!(
        rows.contains("[+] 3 sub-agents thinking (2m 32s)"),
        "{rows}"
    );
    assert!(!rows.contains("Hypatia"));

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
        "[-] 3 sub-agents active (2m 32s)",
        "› Hypatia · thinking (31s) · local-qwen4",
        "Kant · running a tool (2m 32s)",
        "Plato · waiting (2m 32s)",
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
    children(&mut app, vec![child("Arendt")]);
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
    assert!(matches!(rx.try_recv(), Ok(Action::Attach(target)) if target == id));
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
    assert!(matches!(rx.try_recv(), Ok(Action::Attach(target)) if target == parent.id));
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
