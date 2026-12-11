//! Expected strings and order come from the reference agent 1.8.0's
//! `handleReloadCommand` (`interactive-mode.js:5614-5687`).

use super::*;
use crate::{
    app::tests::{attached, key, running},
    network::Update,
    settings::{Applied, Draft, PreferenceFuture, SaveFuture, Session, Snapshot},
};
use crossterm::event::{Event, KeyCode, KeyModifiers};
use quip_types::{
    ContentBlock, ConversationNode, Message, NodeId, NodePayload, PromptTemplateInfo,
    ResourceInventory, Role, Run, RunState, TokenUsage, TurnPreview,
};
use ratatui::style::Style;
use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

const REASON: &str = "MCP servers were not restarted because a turn is running. Run /reload again after it finishes.";

fn text(lines: &[Line<'_>]) -> Vec<String> {
    lines
        .iter()
        .map(|line| line.to_string().trim_end().to_owned())
        .collect()
}

/// The screen at 100 columns and 40 rows.
fn screen(app: &mut App) -> Vec<String> {
    text(&app.inline_document(100, 40))
}

/// A settings host whose saved appearance hides thinking while its flag is
/// set.
struct Host(Arc<AtomicBool>);

impl Source for Host {
    fn open(&self, _paths: &RuntimePaths) -> Result<Snapshot, String> {
        Ok(Snapshot {
            draft: Draft {
                appearance: Appearance {
                    hide_thinking: self.0.load(Ordering::SeqCst),
                    expand_tool_output: false,
                    collapse: Default::default(),
                },
                ..Draft::default()
            },
            models: Vec::new(),
            max_instances: None,
            instance_report: None,
            memory: None,
            hardware_probe: None,
            session: Arc::new(Saves),
            preferences: Default::default(),
            overview: Default::default(),
        })
    }
}

/// A settings host that also saves Show thinking at once, as a settings
/// file does: Ctrl+T's choice lands in the flag.
struct Saving(Arc<AtomicBool>);

impl Source for Saving {
    fn open(&self, paths: &RuntimePaths) -> Result<Snapshot, String> {
        Host(Arc::clone(&self.0)).open(paths)
    }

    fn set_preference(
        &self,
        _paths: &RuntimePaths,
        path: &str,
        value: Option<&str>,
    ) -> PreferenceFuture {
        assert_eq!(path, "appearance.hide_thinking");
        self.0.store(value == Some("true"), Ordering::SeqCst);
        Box::pin(async { Ok(()) })
    }
}

struct Saves;

impl Session for Saves {
    fn validate(&self, _draft: &Draft) -> Result<(), String> {
        Ok(())
    }

    fn save(self: Arc<Self>, _draft: Option<Draft>) -> SaveFuture {
        Box::pin(async {
            Ok(Applied {
                message: "Settings saved. New turns use them.".into(),
                profile: None,
                retry: Default::default(),
            })
        })
    }
}

/// An attached chat whose saved appearance hides thinking.
fn hosted() -> (App, tempfile::TempDir) {
    hosted_by(Arc::new(AtomicBool::new(true)))
}

/// An attached chat whose saved appearance hides thinking while `hide` is
/// set.
fn hosted_by(hide: Arc<AtomicBool>) -> (App, tempfile::TempDir) {
    let root = tempfile::tempdir().unwrap();
    let mut app = attached();
    app.paths =
        Some(RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap());
    app.settings_source = Some(Arc::new(Host(hide)) as Arc<dyn Source>);
    (app, root)
}

fn enter(app: &mut App, text: &str, actions: &mpsc::Sender<Action>) -> bool {
    app.editor.set_text(text).unwrap();
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), actions)
}

/// Polls the reload as the UI tick does until it finished.
async fn finished(app: &mut App, actions: &mpsc::Sender<Action>) {
    for _ in 0..500 {
        if app.poll_reload(actions) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the reload did not finish");
}

fn reloaded(inventory: ResourceInventory, mcp: McpReload) -> Result<ResourceReload, String> {
    Ok(ResourceReload {
        inventory,
        mcp,
        settings: Default::default(),
    })
}

#[test]
fn reload_waits_for_a_streaming_response_and_for_compaction() {
    let mut app = attached();
    let (tx, mut rx) = mpsc::channel(4);
    app.run = Some(running(&app));
    assert!(!enter(&mut app, "/reload", &tx));
    let mut preview = TurnPreview {
        lease: app.run.as_ref().unwrap().lease(),
        stream_id: "stream".into(),
        revision: 1,
        phase: TurnPhase::Compacting,
        text: String::new(),
        thinking: String::new(),
        tools: Vec::new(),
        usage: TokenUsage::default(),
        truncated: false,
        settings_keys: Default::default(),
        text_offset: Default::default(),
        thinking_offset: Default::default(),
    };
    app.update(Update::Preview(preview.clone()));
    assert!(!enter(&mut app, "/reload", &tx));
    preview.phase = TurnPhase::Generating;
    app.update(Update::Preview(preview));
    // A manual compaction waits for its receipt; the reference agent still
    // answers.
    app.run.as_mut().unwrap().state = RunState::Completed;
    assert!(!app.command("/compact", &tx));
    assert!(matches!(rx.try_recv(), Ok(Action::Compact(_))));
    assert!(!enter(&mut app, "/reload", &tx));
    let rows = screen(&mut app);
    let warnings: Vec<_> = rows
        .iter()
        .filter(|row| row.starts_with(" Warning: "))
        .map(String::as_str)
        .collect();
    assert_eq!(
        warnings,
        [
            " Warning: Wait for the current response to finish before reloading.",
            " Warning: Wait for compaction to finish before reloading.",
            " Warning: Wait for compaction to finish before reloading.",
        ]
    );
    // Nothing reloads, and the editor clears as the reference agent's does.
    assert!(rx.try_recv().is_err());
    assert!(app.reload.is_none());
    assert!(app.editor.is_empty());
}

#[test]
fn the_refusal_during_a_streaming_reply_stays_below_the_reply_once_it_is_saved() {
    let mut app = attached();
    app.thinking = true;
    app.transcript.set_visibility(app.thinking, app.tools);
    let (tx, _rx) = mpsc::channel(4);
    let branch = app.branch.clone().unwrap();
    let node = |content: Vec<ContentBlock>, role| ConversationNode {
        id: NodeId::new(),
        session_id: branch.session_id,
        branch_id: branch.id,
        parent: None,
        payload: NodePayload::Message(Message {
            role,
            content,
            ..Message::text(role, "")
        }),
        created_at: 1,
    };
    let text = |text: &str| ContentBlock::Text {
        text: text.into(),
        item: None,
    };
    let prompt = node(vec![text("Reply slowly.")], Role::User);
    app.update(Update::History {
        branch: branch.clone(),
        nodes: vec![prompt.clone()],
        older: false,
        names: Default::default(),
        summaries: Default::default(),
    });
    let run = running(&app);
    app.update(Update::Run(Some(run.clone())));
    app.update(Update::Preview(TurnPreview {
        lease: run.lease(),
        stream_id: "stream".into(),
        revision: 1,
        phase: TurnPhase::Generating,
        text: String::new(),
        thinking: "Streaming slowly.".into(),
        tools: Vec::new(),
        usage: TokenUsage::default(),
        truncated: false,
        settings_keys: Default::default(),
        text_offset: Default::default(),
        thinking_offset: Default::default(),
    }));
    assert!(!enter(&mut app, "/reload", &tx));
    let order = |app: &mut App, needles: &[&str]| {
        let rows = screen(app);
        let found: Vec<_> = needles
            .iter()
            .map(|needle| rows.iter().position(|row| row.contains(needle)))
            .collect();
        assert!(
            found.iter().all(Option::is_some) && found.windows(2).all(|pair| pair[0] < pair[1]),
            "{needles:?} in order in {rows:#?}"
        );
    };
    let warning = "Warning: Wait for the current response to finish before reloading.";
    order(&mut app, &["Reply slowly.", "Streaming slowly.", warning]);
    // The run ends before the next history read brings the saved reply.
    app.update(Update::Run(Some(Run {
        state: RunState::Completed,
        ..run
    })));
    order(&mut app, &["Reply slowly.", warning]);
    let reply = node(
        vec![
            ContentBlock::Thinking {
                text: "Streaming slowly.".into(),
                seal: None,
            },
            text("Slow reply done."),
        ],
        Role::Assistant,
    );
    app.update(Update::History {
        branch,
        nodes: vec![prompt, reply],
        older: false,
        names: Default::default(),
        summaries: Default::default(),
    });
    order(
        &mut app,
        &[
            "Reply slowly.",
            "Streaming slowly.",
            "Slow reply done.",
            warning,
        ],
    );
}

/// The transcript's warning rows.
fn warnings(app: &mut App) -> Vec<String> {
    screen(app)
        .into_iter()
        .filter(|row| row.starts_with(" Warning: "))
        .collect()
}

#[test]
fn reload_refuses_at_once_while_a_receipt_is_pending_but_otherwise_waits_for_it() {
    let mut app = attached();
    let id = app.session.as_ref().unwrap().id;
    let (tx, mut rx) = mpsc::channel(4);
    // A branch summary waits for its receipt; the reference agent's
    // `isCompacting` covers it.
    app.tree = Some(crate::app::tree::Picker::summarizing(id));
    app.pending = true;
    assert!(!enter(&mut app, "/reload", &tx));
    assert!(app.editor.is_empty());
    assert_eq!(
        warnings(&mut app),
        [" Warning: Wait for compaction to finish before reloading."]
    );
    app.tree = None;
    // So does a running turn's pause after Escape.
    app.run = Some(running(&app));
    assert!(!enter(&mut app, " /reload ", &tx));
    assert!(app.editor.is_empty());
    assert_eq!(
        warnings(&mut app)[1..],
        [" Warning: Wait for the current response to finish before reloading."]
    );
    assert!(rx.try_recv().is_err());
    assert!(app.reload.is_none());
    // With nothing to refuse, `/reload` waits for the receipt like other
    // input, and the draft stays.
    app.run = None;
    assert!(!enter(&mut app, "/reload", &tx));
    assert_eq!(app.editor.text(), "/reload");
    assert_eq!(
        app.status,
        "Waiting for the command receipt; your draft is preserved."
    );
    assert_eq!(warnings(&mut app).len(), 2);
    assert!(rx.try_recv().is_err());
    assert!(app.reload.is_none());
}

#[test]
fn the_reload_box_takes_the_editors_place_and_every_key_but_a_double_ctrl_c() {
    let mut app = attached();
    let id = app.session.as_ref().unwrap().id;
    let (tx, mut rx) = mpsc::channel(4);
    assert!(app.open_mcp("", &tx));
    assert!(matches!(rx.try_recv(), Ok(Action::McpPanel { .. })));
    app.status = "Attached.".into();
    // The manager takes the editor's keys, so the reload comes from elsewhere,
    // as the reference agent's extensions can start one.
    app.editor.set_text("draft").unwrap();
    assert!(!app.command("/reload", &tx));
    app.editor.take();
    assert!(matches!(rx.try_recv(), Ok(Action::Reload(session_id)) if session_id == id));
    // The reference agent's `resetExtensionUI` closes the manager.
    assert!(!app.mcp.is_open());
    assert!(app.status.is_empty());
    let rows = screen(&mut app);
    let rule = "─".repeat(100);
    assert_eq!(
        rows[rows.len() - 8..rows.len() - 2],
        [
            "".to_owned(),
            rule.clone(),
            "".to_owned(),
            " Reloading keybindings, extensions, skills, prompts, themes, and context files..."
                .to_owned(),
            "".to_owned(),
            rule,
        ]
    );
    // At 40 columns the text wraps inside its padding.
    let narrow = text(&app.inline_document(40, 30));
    assert_eq!(
        narrow[narrow.len() - 9..narrow.len() - 2],
        [
            "─".repeat(40),
            "".into(),
            " Reloading keybindings, extensions,".into(),
            " skills, prompts, themes, and context".into(),
            " files...".into(),
            "".into(),
            "─".repeat(40),
        ]
    );
    let tools = app.tools;
    for event in [
        key(KeyCode::Char('x'), KeyModifiers::NONE),
        key(KeyCode::Enter, KeyModifiers::NONE),
        key(KeyCode::Esc, KeyModifiers::NONE),
        key(KeyCode::Char('o'), KeyModifiers::CONTROL),
        key(KeyCode::Char('/'), KeyModifiers::NONE),
    ] {
        assert!(!app.key(event, &tx));
    }
    assert_eq!(app.event(Event::Paste("pasted".into()), &tx), (false, true));
    assert!(app.editor.is_empty());
    assert_eq!(app.tools, tools);
    assert!(rx.try_recv().is_err());
    assert!(app.reload.is_some());
    assert!(!app.key(key(KeyCode::Char('c'), KeyModifiers::CONTROL), &tx));
    assert!(app.key(key(KeyCode::Char('c'), KeyModifiers::CONTROL), &tx));
}

#[tokio::test]
async fn a_reload_applies_in_order_once_both_halves_arrive_and_keeps_ctrl_o() {
    let (mut app, _root) = hosted();
    let id = app.session.as_ref().unwrap().id;
    let (tx, mut rx) = mpsc::channel(4);
    app.thinking = true;
    app.tools = true;
    app.transcript.set_visibility(app.thinking, app.tools);
    app.transcript.add_notice("An earlier status".into(), true);
    app.transcript.add_warning("An earlier warning".into());
    app.transcript.add_error("Error: An earlier error".into());
    assert!(!enter(&mut app, "/reload", &tx));
    assert!(matches!(rx.try_recv(), Ok(Action::Reload(session_id)) if session_id == id));
    // The terminal's own files alone do not finish it.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!app.poll_reload(&tx));
    assert!(app.thinking);
    let inventory = ResourceInventory {
        instructions: vec!["/project/AGENTS.md".into()],
        templates: vec![PromptTemplateInfo {
            name: "review".into(),
            description: "Review changes".into(),
            argument_hint: None,
            path: "/project/.quip/prompts/review.md".into(),
            scope: None,
        }],
        ..Default::default()
    };
    // An answer for another chat is not this reload's.
    app.update(Update::Reloaded {
        session_id: SessionId::new(),
        result: Err("another chat".into()),
    });
    assert!(!app.poll_reload(&tx));
    app.update(Update::Reloaded {
        session_id: id,
        result: reloaded(
            inventory.clone(),
            McpReload::NotRestarted {
                reason: REASON.into(),
            },
        ),
    });
    finished(&mut app, &tx).await;
    assert!(app.reload.is_none());
    // The saved appearance hides thinking again; the Ctrl+O state stays.
    assert!(!app.thinking);
    assert!(app.tools);
    assert_eq!(app.resources, inventory);
    app.editor.set_text("/rev").unwrap();
    app.refresh_completion();
    assert!(
        text(&app.completion_rows(100, role("accent"), role("muted")))
            .iter()
            .any(|row| row.starts_with("→ review"))
    );
    app.editor.take();
    app.input.menu.close();
    // Earlier lines are gone; the warning precedes the reference agent's
    // status.
    let rows = screen(&mut app);
    assert!(!rows.iter().any(|row| row.contains("earlier")), "{rows:#?}");
    let warning = rows
        .iter()
        .position(|row| {
            row == " Warning: MCP servers were not restarted because a turn is running. Run /reload again after it"
        })
        .unwrap();
    assert_eq!(rows[warning + 1], " finishes.");
    let status = rows
        .iter()
        .position(|row| {
            row == " Reloaded keybindings, extensions, skills, prompts, themes, and context files"
        })
        .unwrap();
    assert!(warning < status);
    // The box is gone and the editor is back.
    assert!(!rows.iter().any(|row| row.contains("Reloading keybindings")));
    // The daemon's models are read again, and the chat's MCP servers
    // connect again for the attention report.
    assert!(matches!(rx.try_recv(), Ok(Action::ReadChatModels(session_id)) if session_id == id));
    assert!(matches!(rx.try_recv(), Ok(Action::McpReloaded(session_id)) if session_id == id));
    assert!(rx.try_recv().is_err());
}

/// Runs a reload that the daemon answers with an empty inventory, and
/// takes the requests sent after it.
async fn reload_succeeds(
    app: &mut App,
    tx: &mpsc::Sender<Action>,
    rx: &mut mpsc::Receiver<Action>,
) {
    let id = app.session.as_ref().unwrap().id;
    assert!(!enter(app, "/reload", tx));
    assert!(matches!(rx.try_recv(), Ok(Action::Reload(session_id)) if session_id == id));
    app.update(Update::Reloaded {
        session_id: id,
        result: reloaded(ResourceInventory::default(), McpReload::Restarted),
    });
    finished(app, tx).await;
    assert!(matches!(rx.try_recv(), Ok(Action::ReadChatModels(_))));
    assert!(matches!(rx.try_recv(), Ok(Action::McpReloaded(_))));
}

/// The daemon's live settings add their warnings after a successful reload:
/// the settings file's error, then the settings that wait for a restart,
/// then why the MCP servers kept running, and the status last.
#[tokio::test]
async fn a_reload_warns_about_the_daemons_settings_before_its_mcp_servers() {
    let (mut app, _root) = hosted();
    let id = app.session.as_ref().unwrap().id;
    let (tx, mut rx) = mpsc::channel(4);
    assert!(!enter(&mut app, "/reload", &tx));
    assert!(matches!(rx.try_recv(), Ok(Action::Reload(_))));
    let mut reload = reloaded(
        ResourceInventory::default(),
        McpReload::NotRestarted {
            reason: "MCP kept running.".into(),
        },
    )
    .unwrap();
    reload.settings = Some(quip_types::LiveSettingsStatus {
        restart_pending: vec!["execution.model".into(), "model_storage".into()],
        error: Some("unknown key `colour`".into()),
        ..Default::default()
    });
    app.update(Update::Reloaded {
        session_id: id,
        result: Ok(reload),
    });
    finished(&mut app, &tx).await;
    let rows = screen(&mut app);
    let position = |needle: &str| {
        rows.iter()
            .position(|row| row.contains(needle))
            .unwrap_or_else(|| panic!("{needle} in {rows:#?}"))
    };
    let order = [
        "Warning: settings.toml error: unknown key `colour`",
        "Warning: Settings need a daemon restart to apply: execution.model,",
        "Warning: MCP kept running.",
        "Reloaded keybindings",
    ]
    .map(position);
    assert!(order.windows(2).all(|pair| pair[0] < pair[1]), "{rows:#?}");
}

#[tokio::test]
async fn a_reload_keeps_a_ctrl_t_choice_unless_the_saved_choice_changed() {
    let hide = Arc::new(AtomicBool::new(false));
    let (mut app, _root) = hosted_by(Arc::clone(&hide));
    let (tx, mut rx) = mpsc::channel(4);
    // Startup applied the saved appearance, which shows thinking.
    app.apply_appearance(Appearance {
        hide_thinking: false,
        expand_tool_output: false,
        collapse: Default::default(),
    });
    let ctrl_t = key(KeyCode::Char('t'), KeyModifiers::CONTROL);
    app.key(ctrl_t, &tx);
    assert!(!app.thinking);
    // The reference agent's Ctrl+T saves the choice, so its reload reads it
    // back.
    reload_succeeds(&mut app, &tx, &mut rx).await;
    assert!(!app.thinking);
    app.key(ctrl_t, &tx);
    assert!(app.thinking);
    reload_succeeds(&mut app, &tx, &mut rx).await;
    assert!(app.thinking);
    // A change to the saved choice since applies.
    hide.store(true, Ordering::SeqCst);
    reload_succeeds(&mut app, &tx, &mut rx).await;
    assert!(!app.thinking);
    app.key(ctrl_t, &tx);
    reload_succeeds(&mut app, &tx, &mut rx).await;
    assert!(app.thinking);
    assert!(rx.try_recv().is_err());
}

/// A Ctrl+T choice that was saved counts as applied, so a later change to
/// the saved choice made elsewhere still applies at the next reload.
#[tokio::test]
async fn a_reload_applies_a_change_made_elsewhere_after_a_saved_ctrl_t_choice() {
    let hide = Arc::new(AtomicBool::new(false));
    let (mut app, _root) = hosted_by(Arc::clone(&hide));
    app.settings_source = Some(Arc::new(Saving(Arc::clone(&hide))) as Arc<dyn Source>);
    let (tx, mut rx) = mpsc::channel(4);
    app.apply_appearance(Appearance {
        hide_thinking: false,
        expand_tool_output: false,
        collapse: Default::default(),
    });
    app.key(key(KeyCode::Char('t'), KeyModifiers::CONTROL), &tx);
    assert!(!app.thinking);
    for _ in 0..500 {
        if app.poll_preference_writes(&tx) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(hide.load(Ordering::SeqCst), "Ctrl+T's choice was saved");
    assert_eq!(app.saved_hide_thinking, Some(true));
    // Another terminal shows thinking again in the file.
    hide.store(false, Ordering::SeqCst);
    reload_succeeds(&mut app, &tx, &mut rx).await;
    assert!(app.thinking);
    assert!(rx.try_recv().is_err());
}

#[test]
fn a_failed_reload_changes_nothing_and_says_why() {
    let mut app = attached();
    let id = app.session.as_ref().unwrap().id;
    let (tx, mut rx) = mpsc::channel(4);
    let inventory = ResourceInventory {
        instructions: vec!["/project/AGENTS.md".into()],
        ..Default::default()
    };
    app.update(Update::Resources {
        session_id: id,
        inventory: inventory.clone(),
    });
    app.transcript.add_warning("An earlier warning".into());
    assert!(!enter(&mut app, "/reload", &tx));
    assert!(matches!(rx.try_recv(), Ok(Action::Reload(_))));
    app.update(Update::Reloaded {
        session_id: id,
        result: Err("the daemon did not answer within 30 seconds".into()),
    });
    assert!(app.poll_reload(&tx));
    assert!(app.reload.is_none());
    assert_eq!(app.resources, inventory);
    let rows = screen(&mut app);
    assert!(rows.contains(&" Warning: An earlier warning".to_owned()));
    assert!(rows.contains(
        &" Error: Reload failed: the daemon did not answer within 30 seconds".to_owned()
    ));
    assert!(!rows.iter().any(
        |row| row.contains("Reload") && (row.contains("Reloaded") || row.contains("Reloading"))
    ));
    assert!(rx.try_recv().is_err());
    // The editor is back.
    assert!(!enter(&mut app, "/reload", &tx));
    assert!(matches!(rx.try_recv(), Ok(Action::Reload(_))));
}

#[test]
fn leaving_the_chat_ends_its_reload_without_a_message() {
    let mut app = attached();
    let id = app.session.as_ref().unwrap().id;
    let (tx, mut rx) = mpsc::channel(4);
    assert!(!enter(&mut app, "/reload", &tx));
    assert!(matches!(rx.try_recv(), Ok(Action::Reload(_))));
    let other = attached();
    let mut session = other.session.clone().unwrap();
    session.cwd = "/other".into();
    app.update(Update::Attached {
        ephemeral: false,
        session: Box::new(session),
        branch: other.branch.clone().unwrap(),
        nodes: Vec::new(),
        run: None,
        names: Default::default(),
        summaries: Default::default(),
    });
    assert!(app.reload.is_none());
    app.update(Update::Reloaded {
        session_id: id,
        result: reloaded(ResourceInventory::default(), McpReload::Restarted),
    });
    assert!(!app.poll_reload(&tx));
    assert!(
        !screen(&mut app)
            .iter()
            .any(|row| row.contains("Reload") || row.contains("Reloading"))
    );
    assert!(rx.try_recv().is_err());

    // A chat deleted elsewhere ends it the same way.
    assert!(!enter(&mut app, "/reload", &tx));
    assert!(matches!(rx.try_recv(), Ok(Action::Reload(_))));
    app.session = None;
    assert!(app.poll_reload(&tx));
    assert!(app.reload.is_none());
    assert!(rx.try_recv().is_err());
}

#[test]
fn without_a_chat_reload_reads_only_the_terminals_files() {
    let mut app = App::default();
    let (tx, mut rx) = mpsc::channel(4);
    assert!(!app.command("/reload", &tx));
    assert!(app.poll_reload(&tx));
    assert!(rx.try_recv().is_err());
    assert!(screen(&mut app).contains(
        &" Reloaded keybindings, extensions, skills, prompts, themes, and context files".to_owned()
    ));
}

#[test]
fn reload_warnings_follow_their_order() {
    assert_eq!(
        reload_warnings(
            Some("invalid TOML at `skills.additional_dirs`"),
            &["execution.model".into(), "model_storage".into()],
            &McpReload::NotRestarted {
                reason: REASON.into()
            },
        ),
        [
            "settings.toml error: invalid TOML at `skills.additional_dirs`",
            "Settings need a daemon restart to apply: execution.model, model_storage. Choose \"Apply saved settings / reload resources\" in /settings.",
            REASON,
        ]
    );
    for mcp in [McpReload::Restarted, McpReload::Unavailable] {
        assert!(reload_warnings(None, &[], &mcp).is_empty());
    }
}

#[tokio::test]
async fn a_settings_save_reads_the_chats_inventory_again_quietly() {
    let (mut app, _root) = hosted();
    let id = app.session.as_ref().unwrap().id;
    let (tx, mut rx) = mpsc::channel(4);
    app.open_settings();
    // "Apply saved settings / reload resources", the row above the last one.
    for _ in 0..64 {
        app.key(key(KeyCode::Down, KeyModifiers::NONE), &tx);
    }
    app.key(key(KeyCode::Up, KeyModifiers::NONE), &tx);
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
    for _ in 0..500 {
        app.poll_settings(&tx);
        if app.settings.is_none() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(app.settings.is_none());
    assert!(matches!(rx.try_recv(), Ok(Action::ReadResources(session_id)) if session_id == id));
    // A save may restart the daemon or change its memory mode, so the
    // capacity is read again too.
    assert!(matches!(rx.try_recv(), Ok(Action::CapacityCheck)));
    assert!(rx.try_recv().is_err());
    assert!(app.reload.is_none());
    assert!(
        !screen(&mut app)
            .iter()
            .any(|row| row.contains("Reloaded keybindings"))
    );
}

/// The menu rows for `draft`, typed into the editor.
fn menu_rows(app: &mut App, draft: &str) -> Vec<String> {
    app.editor.set_text(draft).unwrap();
    app.refresh_completion();
    text(
        &app.input
            .menu
            .render(100, Style::default(), Style::default()),
    )
}

#[tokio::test]
async fn the_inventory_and_each_reload_give_the_menu_their_skill_commands() {
    let mut app = attached();
    let id = app.session.as_ref().unwrap().id;
    let (tx, mut rx) = mpsc::channel(4);
    let skills = |names: &[&str]| ResourceInventory {
        skills: names
            .iter()
            .map(|name| quip_types::SkillInfo {
                name: (*name).into(),
                description: format!("Use {name}"),
                path: format!("/skills/{name}/SKILL.md"),
                scope: quip_types::ResourceScope::User,
                package: None,
                model_invocable: true,
            })
            .collect(),
        ..Default::default()
    };
    app.update(Update::Resources {
        session_id: id,
        inventory: skills(&["fix-slop"]),
    });
    assert_eq!(
        menu_rows(&mut app, "/skill:"),
        ["→ skill:fix-slop  [u] Use fix-slop"]
    );
    app.editor.clear();
    app.input.menu.close();
    assert!(!enter(&mut app, "/reload", &tx));
    assert!(matches!(rx.try_recv(), Ok(Action::Reload(session_id)) if session_id == id));
    app.update(Update::Reloaded {
        session_id: id,
        result: reloaded(skills(&["review-pr"]), McpReload::Restarted),
    });
    finished(&mut app, &tx).await;
    assert_eq!(
        menu_rows(&mut app, "/skill:"),
        ["→ skill:review-pr  [u] Use review-pr"]
    );
    // An inventory read after the reload replaces them again, and with an
    // open menu it updates the rows at once.
    app.update(Update::Resources {
        session_id: id,
        inventory: skills(&["review-pr", "release"]),
    });
    assert_eq!(
        text(
            &app.input
                .menu
                .render(100, Style::default(), Style::default())
        ),
        [
            "→ skill:review-pr  [u] Use review-pr",
            "  skill:release    [u] Use release",
        ]
    );
}
