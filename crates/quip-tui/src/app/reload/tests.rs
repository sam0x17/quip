//! Expected strings and order come from the reference agent 1.8.0's
//! `handleReloadCommand` (`interactive-mode.js:5614-5687`).

use super::*;
use crate::{
    app::tests::{attached, key, running},
    keymap::Action as KeyAction,
    network::Update,
    settings::{Applied, Draft, PreferenceFuture, SaveFuture, Session, Snapshot},
    theme::{BUILTINS, controller::ThemeController, registry::SYSTEM},
};
use crossterm::event::{Event, KeyCode, KeyModifiers};
use quip_types::{
    ContentBlock, ConversationNode, Message, NodeId, NodePayload, PromptTemplateInfo,
    ResourceInventory, Role, Run, RunState, TerminalPreferences, TokenUsage, TurnPreview,
};
use ratatui::style::{Color, Style};
use std::{
    ffi::OsString,
    path::Path,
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
                    theme: None,
                },
                ..Draft::default()
            },
            models: Vec::new(),
            max_instances: None,
            instance_report: None,
            memory: None,
            hardware_probe: None,
            session: Arc::new(Saves),
            theme_paths: Vec::new(),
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
        steerable: true,
        settled_tools: None,
        cache_apart: None,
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
        summarized_bytes: None,
        prefill: None,
        notices: Vec::new(),
        wait: None,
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
        step_ms: None,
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
        steerable: true,
        settled_tools: None,
        cache_apart: None,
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
        summarized_bytes: None,
        prefill: None,
        notices: Vec::new(),
        wait: None,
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
    // The daemon's models are read again, the chat's MCP servers connect
    // again for the attention report, and the folder's trust is read for
    // resources waiting for review.
    assert!(matches!(rx.try_recv(), Ok(Action::ReadChatModels(session_id)) if session_id == id));
    assert!(matches!(rx.try_recv(), Ok(Action::McpReloaded(session_id)) if session_id == id));
    assert!(matches!(
        rx.try_recv(),
        Ok(Action::ReadTrust { session_id, read: crate::network::trust::Read::Reloaded }) if session_id == id
    ));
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
    assert!(matches!(rx.try_recv(), Ok(Action::ReadTrust { .. })));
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
        theme: None,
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
        theme: None,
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

/// Polls the settings panel as the UI tick does until its save closed it.
async fn settings_closed(app: &mut App, actions: &mpsc::Sender<Action>) {
    for _ in 0..500 {
        app.poll_settings(actions);
        if app.settings.is_none() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the settings save did not finish");
}

#[tokio::test]
async fn a_settings_save_reads_the_chats_inventory_again_quietly() {
    let (mut app, _root) = hosted();
    let id = app.session.as_ref().unwrap().id;
    let (tx, mut rx) = mpsc::channel(4);
    app.open_settings();
    // "Automatic model retry", two rows above the last one, changes the
    // draft; "Save and apply changes" below it saves the draft.
    // Up wraps from the first setting to the last.
    app.key(key(KeyCode::Up, KeyModifiers::NONE), &tx);
    app.key(key(KeyCode::Up, KeyModifiers::NONE), &tx);
    app.key(key(KeyCode::Up, KeyModifiers::NONE), &tx);
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
    app.key(key(KeyCode::Down, KeyModifiers::NONE), &tx);
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
    settings_closed(&mut app, &tx).await;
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

#[tokio::test]
async fn apply_saved_settings_reloads_as_reload_does() {
    let (mut app, _root) = hosted();
    let id = app.session.as_ref().unwrap().id;
    let (tx, mut rx) = mpsc::channel(4);
    app.transcript.add_notice("Earlier notice".into(), false);
    app.open_settings();
    // "Apply saved settings / reload resources", the row above the last
    // one, with no change in the draft.
    // Up wraps from the first setting to the last.
    app.key(key(KeyCode::Up, KeyModifiers::NONE), &tx);
    app.key(key(KeyCode::Up, KeyModifiers::NONE), &tx);
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
    settings_closed(&mut app, &tx).await;
    assert!(matches!(rx.try_recv(), Ok(Action::Reload(session_id)) if session_id == id));
    // The capacity is read again after any save.
    assert!(matches!(rx.try_recv(), Ok(Action::CapacityCheck)));
    assert!(rx.try_recv().is_err());
    assert!(app.reloading());
    assert!(
        screen(&mut app)
            .iter()
            .any(|row| row.contains("Reloading keybindings"))
    );
    app.update(Update::Reloaded {
        session_id: id,
        result: reloaded(ResourceInventory::default(), McpReload::Restarted),
    });
    finished(&mut app, &tx).await;
    // The panel's message stays after the reload's rebuild, before its
    // status.
    assert_eq!(
        lines(&mut app),
        ["Settings saved. New turns use them.", RELOADED]
    );
    assert!(matches!(rx.try_recv(), Ok(Action::ReadChatModels(session_id)) if session_id == id));
    assert!(matches!(rx.try_recv(), Ok(Action::McpReloaded(session_id)) if session_id == id));
    // As after /reload, the folder's trust is read for resources waiting
    // for review.
    assert!(matches!(
        rx.try_recv(),
        Ok(Action::ReadTrust { session_id, read: crate::network::trust::Read::Reloaded }) if session_id == id
    ));
    assert!(rx.try_recv().is_err());

    // While a response streams, the panel's message is followed by the
    // reference agent's refusal.
    app.run = Some(running(&app));
    app.reload_after_apply(&tx, "Shared settings applied.".into());
    assert!(rx.try_recv().is_err());
    assert!(!app.reloading());
    assert_eq!(
        lines(&mut app)[2..],
        [
            "Shared settings applied.",
            "Warning: Wait for the current response to finish before reloading.",
        ]
    );
}

#[test]
fn a_failed_reload_after_apply_shows_the_panels_message_before_its_error() {
    let mut app = attached();
    let id = app.session.as_ref().unwrap().id;
    let (tx, mut rx) = mpsc::channel(4);
    app.transcript.add_notice("Earlier notice".into(), false);
    app.reload_after_apply(&tx, "Settings saved.".into());
    assert!(matches!(rx.try_recv(), Ok(Action::Reload(session_id)) if session_id == id));
    app.update(Update::Reloaded {
        session_id: id,
        result: Err("the daemon did not answer within 30 seconds".into()),
    });
    assert!(app.poll_reload(&tx));
    assert_eq!(
        lines(&mut app),
        [
            "Earlier notice",
            "Settings saved.",
            "Error: Reload failed: the daemon did not answer within 30 seconds",
        ]
    );

    // A request that cannot be sent starts no reload, and the message
    // still shows.
    let mut app = attached();
    let (tx, _rx) = mpsc::channel(1);
    tx.try_send(Action::Latest).unwrap();
    app.reload_after_apply(&tx, "Shared settings applied.".into());
    assert!(!app.reloading());
    assert_eq!(app.status, QUEUE_BUSY);
    assert_eq!(lines(&mut app), ["Shared settings applied."]);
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

/// A theme file copying the built-in dark theme, named `name`, with its own
/// accent.
fn theme_file(dir: &Path, name: &str, accent: &str) {
    let mut document: serde_json::Value = serde_json::from_str(BUILTINS[0].1).unwrap();
    document["name"] = name.into();
    document["colors"]["accent"] = accent.into();
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join(format!("{name}.json")), document.to_string()).unwrap();
}

/// A settings host whose saved appearance is `appearance` and whose
/// `theme_paths` are `paths`.
struct Saved(Appearance, Vec<PathBuf>);

impl Source for Saved {
    fn open(&self, _paths: &RuntimePaths) -> Result<Snapshot, String> {
        Ok(Snapshot {
            draft: Draft {
                appearance: self.0.clone(),
                ..Draft::default()
            },
            models: Vec::new(),
            max_instances: None,
            instance_report: None,
            memory: None,
            hardware_probe: None,
            session: Arc::new(Saves),
            theme_paths: self.1.clone(),
            preferences: Default::default(),
            overview: Default::default(),
        })
    }
}

/// A saved appearance that names `theme`.
fn saved(theme: &str) -> Saved {
    Saved(
        Appearance {
            theme: Some(theme.into()),
            ..Appearance::default()
        },
        Vec::new(),
    )
}

/// A settings host whose settings cannot be read, as while `settings.toml`
/// is part way through an edit.
struct Unreadable;

impl Source for Unreadable {
    fn open(&self, _paths: &RuntimePaths) -> Result<Snapshot, String> {
        Err("settings.toml: expected `=`".into())
    }
}

/// The terminal's files under a temporary config directory, read with an
/// empty environment so nothing outside it is read.
fn client_load(config: &Path, source: Option<&dyn Source>) -> ClientLoad {
    client_load_with(config, source, &Presentation::default(), &[])
}

/// [`client_load`] with this run's theme options and the saved
/// `theme_paths` in use.
fn client_load_with(
    config: &Path,
    source: Option<&dyn Source>,
    options: &Presentation,
    kept_theme_paths: &[PathBuf],
) -> ClientLoad {
    let paths = RuntimePaths::new(config.join("state"), config).unwrap();
    let settings = source.and_then(|source| source.open(&paths).ok());
    let loaded = presentation::load_in(
        presentation::Directories::new(&paths, None),
        settings.as_ref(),
        options,
        Platform::default(),
        kept_theme_paths,
        |_: &str| None::<OsString>,
        config,
    );
    ClientLoad::new(settings, loaded)
}

/// The terminal's half, read.
fn read(load: ClientLoad) -> Client {
    Client::Read(Some(Box::new(load)))
}

/// The transcript's lines, without blank ones.
fn lines(app: &mut App) -> Vec<String> {
    app.transcript
        .rows(100)
        .iter()
        .map(|row| row.to_string().trim().to_owned())
        .filter(|row| !row.is_empty())
        .collect()
}

fn exit_keys(app: &App) -> Vec<String> {
    app.keymap
        .keys(KeyAction::AppExit)
        .iter()
        .map(|key| key.raw().to_owned())
        .collect()
}

/// An attached chat whose theme setting names `mint`, a theme in its config
/// directory, and whose terminal shows it.
fn themed_chat(config: &Path) -> App {
    theme_file(&config.join("themes"), "mint", "#00ff88");
    let mut app = attached();
    let load = client_load(config, None);
    app.theme = ThemeController::new(load.themes, Some("mint".into()), None, None);
    app.theme.set_truecolor(true);
    app.apply_theme();
    app
}

/// Submits `/reload` and gives it the terminal's half `client`.
fn reload_with(app: &mut App, tx: &mpsc::Sender<Action>, client: ClientLoad) {
    app.editor.set_text("/reload").unwrap();
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), tx);
    app.reload.as_mut().expect("a reload").client = read(client);
}

/// The daemon's successful answer for the attached chat's reload.
fn answer(app: &mut App) {
    let id = app.session.as_ref().unwrap().id;
    app.update(Update::Reloaded {
        session_id: id,
        result: reloaded(ResourceInventory::default(), McpReload::Restarted),
    });
}

#[test]
fn a_failed_daemon_half_changes_nothing_in_the_terminal() {
    let config = tempfile::tempdir().unwrap();
    let (tx, mut rx) = mpsc::channel(4);
    let mut app = themed_chat(config.path());
    let accent = role("accent");
    app.transcript.add_notice("Earlier notice".into(), false);
    std::fs::write(
        config.path().join("keybindings.toml"),
        "\"app.exit\" = \"ctrl+q\"\n",
    )
    .unwrap();
    theme_file(&config.path().join("themes"), "mint", "#123456");
    let client = client_load(config.path(), Some(&saved("dark")));
    reload_with(&mut app, &tx, client);
    let id = app.session.as_ref().unwrap().id;
    assert!(matches!(rx.try_recv().unwrap(), Action::Reload(s) if s == id));
    assert!(!app.poll_reload(&tx), "the daemon has not answered");
    app.update(Update::Reloaded {
        session_id: id,
        result: Err("the daemon did not answer within 30 seconds".into()),
    });
    assert!(app.poll_reload(&tx));
    assert!(!app.reloading());
    assert_eq!(
        lines(&mut app),
        [
            "Earlier notice",
            "Error: Reload failed: the daemon did not answer within 30 seconds",
        ]
    );
    assert_eq!(exit_keys(&app), ["ctrl+d"]);
    assert_eq!(app.theme.setting(), Some("mint"));
    assert_eq!(role("accent"), accent);
    assert!(!app.query_colors);
}

#[test]
fn a_reload_applies_the_keybindings_and_themes_before_its_status() {
    let config = tempfile::tempdir().unwrap();
    let (tx, mut rx) = mpsc::channel(8);
    let mut app = themed_chat(config.path());
    assert_eq!(role("accent").fg, Some(Color::Rgb(0x00, 0xff, 0x88)));
    std::fs::write(
        config.path().join("keybindings.toml"),
        "\"app.exit\" = \"ctrl+q\"\n",
    )
    .unwrap();
    // The file and the setting change, and a new theme appears.
    theme_file(&config.path().join("themes"), "mint", "#123456");
    theme_file(&config.path().join("themes"), "rose", "#ff0088");
    let client = client_load(config.path(), Some(&saved("rose")));
    reload_with(&mut app, &tx, client);
    answer(&mut app);
    assert!(app.poll_reload(&tx));
    assert_eq!(lines(&mut app), [RELOADED]);
    assert_eq!(exit_keys(&app), ["ctrl+q"]);
    assert_eq!(app.theme.setting(), Some("rose"));
    assert_eq!(role("accent").fg, Some(Color::Rgb(0xff, 0x00, 0x88)));
    assert_eq!(
        app.theme.registry().names(),
        [SYSTEM, "dark", "light", "mint", "rose"]
    );
    assert!(
        std::mem::take(&mut app.query_colors),
        "the terminal is asked for its colors again"
    );
    while rx.try_recv().is_ok() {}

    // A theme that cannot load reports after the rebuild and before the
    // status.
    let client = client_load(config.path(), Some(&saved("absent")));
    reload_with(&mut app, &tx, client);
    answer(&mut app);
    assert!(app.poll_reload(&tx));
    assert_eq!(
        lines(&mut app),
        [
            "Error: Failed to load theme \"absent\": Theme not found: absent",
            "Fell back to the system theme.",
            RELOADED,
        ]
    );
}

#[test]
fn a_reload_applies_the_saved_terminal_table_before_the_theme() {
    use crate::terminal_caps::{Detector, Environment, ImageProtocol, TerminalCapabilities};
    use quip_types::AutoBool;
    let config = tempfile::tempdir().unwrap();
    let (tx, _rx) = mpsc::channel(8);
    let mut app = themed_chat(config.path());
    app.detect_terminal(Detector::new(
        Environment::of(&[("KITTY_WINDOW_ID", "1")]),
        || panic!("tmux is asked only inside tmux"),
    ));
    app.apply_theme();
    assert_eq!(role("accent").fg, Some(Color::Rgb(0x00, 0xff, 0x88)));

    // The saved table is read with the settings, and kept when they cannot
    // be read.
    assert_eq!(
        client_load(config.path(), Some(&saved("mint"))).ui,
        Some(UiPreferences::default())
    );
    assert_eq!(client_load(config.path(), Some(&Unreadable)).ui, None);
    assert_eq!(client_load(config.path(), None).ui, None);

    let mut client = client_load(config.path(), Some(&saved("mint")));
    let terminal = TerminalPreferences {
        hyperlinks: AutoBool::Off,
        true_color: AutoBool::Off,
        ..TerminalPreferences::default()
    };
    client.ui = Some(UiPreferences {
        terminal,
        ..UiPreferences::default()
    });
    reload_with(&mut app, &tx, client);
    // Nothing changes before the daemon answers.
    assert!(app.capabilities.true_color);
    answer(&mut app);
    assert!(app.poll_reload(&tx));
    assert_eq!(app.preferences.ui.terminal, terminal);
    assert_eq!(
        app.capabilities,
        TerminalCapabilities {
            images: Some(ImageProtocol::Kitty),
            true_color: false,
            hyperlinks: false,
        }
    );
    // The theme is drawn from the 256-color palette.
    assert!(
        matches!(role("accent").fg, Some(Color::Indexed(_))),
        "{:?}",
        role("accent").fg
    );

    // Settings that cannot be read keep the table in use.
    let client = client_load(config.path(), Some(&Unreadable));
    reload_with(&mut app, &tx, client);
    answer(&mut app);
    assert!(app.poll_reload(&tx));
    assert_eq!(app.preferences.ui.terminal, terminal);
    assert!(!app.capabilities.true_color);
}

#[test]
fn a_reload_reads_ui_again_but_keeps_the_layout_and_the_header() {
    use quip_types::{DoubleEscapeAction, QuietStartup, TreeFilterMode, TuiMode};
    let config = tempfile::tempdir().unwrap();
    let (tx, mut rx) = mpsc::channel(8);
    let mut app = themed_chat(config.path());
    let id = app.session.as_ref().unwrap().id;
    let fullscreen = app.fullscreen;
    let quiet = app.preferences.quiet_startup;
    let inventory = ResourceInventory {
        skills: vec![quip_types::SkillInfo {
            name: "fix-slop".into(),
            description: "Use fix-slop".into(),
            path: "/skills/fix-slop/SKILL.md".into(),
            scope: quip_types::ResourceScope::User,
            package: None,
            model_invocable: true,
        }],
        ..Default::default()
    };
    let mut reload = |app: &mut App, ui: Option<UiPreferences>| {
        while rx.try_recv().is_ok() {}
        let mut client = client_load(config.path(), Some(&saved("mint")));
        client.ui = ui;
        app.editor.clear();
        app.input.menu.close();
        reload_with(app, &tx, client);
        app.update(Update::Reloaded {
            session_id: id,
            result: reloaded(inventory.clone(), McpReload::Restarted),
        });
        assert!(app.poll_reload(&tx));
    };
    let lists_skill = |app: &mut App| {
        text(app.loaded_resources(200))
            .iter()
            .any(|row| row.contains("Loaded 1 skill"))
    };
    reload(&mut app, Some(UiPreferences::default()));
    assert!(lists_skill(&mut app));
    assert_eq!(
        menu_rows(&mut app, "/skill:"),
        ["→ skill:fix-slop  [u] Use fix-slop"]
    );
    // Five commands and the menu's position line.
    assert_eq!(menu_rows(&mut app, "/").len(), 6);

    // A file saved elsewhere applies at the next reload, as the reference
    // agent's reload applies its settings again: the menu's skills and rows,
    // the editor padding, copy on select, the double-Escape action and the
    // tree filter. The layout and the startup header stay as they started.
    let saved_ui = UiPreferences {
        tui_mode: TuiMode::Regular,
        double_escape_action: DoubleEscapeAction::Fork,
        tree_filter_mode: TreeFilterMode::UserOnly,
        quiet_startup: QuietStartup::On,
        editor_padding_x: 3,
        autocomplete_max_visible: 3,
        skill_commands: false,
        copy_on_select: false,
        ..UiPreferences::default()
    };
    reload(&mut app, Some(saved_ui));
    assert_eq!(app.preferences.ui, saved_ui);
    assert_eq!(app.editor_columns(80).padding, 3);
    assert_eq!(app.input.menu.max_visible.rows(), 3);
    assert!(menu_rows(&mut app, "/skill:").is_empty());
    assert_eq!(menu_rows(&mut app, "/").len(), 4);
    assert_eq!(app.fullscreen, fullscreen);
    assert_eq!(app.preferences.quiet_startup, quiet);
    assert!(!lists_skill(&mut app));

    // Settings that cannot be read keep the table in use, and saved defaults
    // apply again.
    reload(&mut app, None);
    assert_eq!(app.preferences.ui, saved_ui);
    assert!(!lists_skill(&mut app));
    assert!(menu_rows(&mut app, "/skill:").is_empty());
    reload(&mut app, Some(UiPreferences::default()));
    assert!(lists_skill(&mut app));
    assert_eq!(app.preferences.ui, UiPreferences::default());
    assert_eq!(app.editor_columns(80).padding, 0);
    assert_eq!(app.input.menu.max_visible.rows(), 5);
    assert_eq!(
        menu_rows(&mut app, "/skill:"),
        ["→ skill:fix-slop  [u] Use fix-slop"]
    );
}

#[test]
fn only_a_successful_reload_quiets_the_expanded_listing_and_keeps_diagnostics() {
    use quip_types::QuietStartup;

    let config = tempfile::tempdir().unwrap();
    let (tx, mut rx) = mpsc::channel(8);
    let mut app = attached();
    let id = app.session.as_ref().unwrap().id;
    let inventory = ResourceInventory {
        instructions: vec!["/project/AGENTS.md".into()],
        diagnostics: vec!["Context file is too large".into()],
        ..Default::default()
    };
    app.resources = inventory.clone();
    app.startup_expanded = true;
    let ui = UiPreferences {
        quiet_startup: QuietStartup::Header,
        ..UiPreferences::default()
    };
    // A settings edit alone leaves the current listing on screen.
    app.apply_ui(ui);
    let listed = |app: &mut App| {
        let rows = text(app.loaded_resources(100));
        assert!(rows.iter().any(|row| row == "[Resource diagnostics]"));
        rows.iter().any(|row| row == "[Context]")
    };
    assert!(listed(&mut app));

    for success in [false, true] {
        while rx.try_recv().is_ok() {}
        let mut client = client_load(config.path(), None);
        client.ui = Some(ui);
        reload_with(&mut app, &tx, client);
        assert!(!app.poll_reload(&tx));
        assert!(listed(&mut app));
        let result = if success {
            reloaded(inventory.clone(), McpReload::Restarted)
        } else {
            Err("reload refused".into())
        };
        app.update(Update::Reloaded {
            session_id: id,
            result,
        });
        assert!(app.poll_reload(&tx));
        assert!(app.startup_expanded);
        assert_eq!(app.preferences.quiet_startup, QuietStartup::Off);
        assert_eq!(listed(&mut app), !success);
    }
}

#[test]
fn a_reload_keeps_use_theme_and_the_setting_when_settings_cannot_be_read() {
    let config = tempfile::tempdir().unwrap();
    let (tx, _rx) = mpsc::channel(8);
    theme_file(&config.path().join("themes"), "mint", "#00ff88");
    let mut app = attached();
    let load = client_load(config.path(), None);
    app.theme = ThemeController::new(load.themes, Some("dark".into()), Some("mint".into()), None);
    app.theme.set_truecolor(true);
    app.apply_theme();
    theme_file(&config.path().join("themes"), "mint", "#123456");
    // No settings host: the saved setting stays as it was.
    let client = client_load(config.path(), None);
    reload_with(&mut app, &tx, client);
    answer(&mut app);
    assert!(app.poll_reload(&tx));
    assert_eq!(app.theme.setting(), Some("dark"));
    assert_eq!(app.theme.run_override(), Some("mint"));
    assert_eq!(role("accent").fg, Some(Color::Rgb(0x12, 0x34, 0x56)));
}

#[test]
fn settings_that_cannot_be_read_keep_the_theme_files_their_theme_paths_listed() {
    let config = tempfile::tempdir().unwrap();
    let (tx, _rx) = mpsc::channel(4);
    theme_file(&config.path().join("elsewhere"), "listed", "#00ff88");
    let listing = Saved(
        Appearance {
            theme: Some("listed".into()),
            ..Appearance::default()
        },
        vec!["elsewhere/listed.json".into()],
    );
    let mut app = App::default();
    let load = client_load(config.path(), Some(&listing));
    app.theme_paths = load.theme_paths;
    app.theme = ThemeController::new(load.themes, Some("listed".into()), None, None);
    app.theme.set_truecolor(true);
    app.apply_theme();
    assert_eq!(app.theme.active(), "listed");
    theme_file(&config.path().join("elsewhere"), "listed", "#123456");

    // The settings file cannot be read at `/reload`: the theme its
    // `theme_paths` listed is read again and stays, with no fallback notice.
    let kept = app.theme_paths.clone();
    let client = client_load_with(
        config.path(),
        Some(&Unreadable),
        &Presentation::default(),
        &kept,
    );
    reload_with(&mut app, &tx, client);
    assert!(app.poll_reload(&tx));
    assert_eq!(lines(&mut app), [RELOADED]);
    assert_eq!(app.theme.setting(), Some("listed"));
    assert_eq!(app.theme.active(), "listed");
    assert_eq!(role("accent").fg, Some(Color::Rgb(0x12, 0x34, 0x56)));
    assert_eq!(app.theme_paths, [PathBuf::from("elsewhere/listed.json")]);

    // Settings read again replace them.
    let kept = app.theme_paths.clone();
    let client = client_load_with(
        config.path(),
        Some(&Saved(Appearance::default(), Vec::new())),
        &Presentation::default(),
        &kept,
    );
    reload_with(&mut app, &tx, client);
    assert!(app.poll_reload(&tx));
    assert!(app.theme_paths.is_empty());
    assert_eq!(app.theme.active(), SYSTEM);
}

#[test]
fn without_a_chat_the_keybindings_reload_too() {
    let config = tempfile::tempdir().unwrap();
    let (tx, mut rx) = mpsc::channel(4);
    let mut app = App::default();
    std::fs::write(
        config.path().join("keybindings.json"),
        r#"{"app.exit": "ctrl+q"}"#,
    )
    .unwrap();
    let client = client_load(config.path(), None);
    reload_with(&mut app, &tx, client);
    assert!(rx.try_recv().is_err(), "nothing goes to the daemon");
    assert!(app.poll_reload(&tx));
    assert_eq!(lines(&mut app), [RELOADED]);
    assert_eq!(exit_keys(&app), ["ctrl+q"]);
}

#[test]
fn a_terminal_read_that_stopped_changes_nothing_of_the_terminal_s() {
    let (tx, mut rx) = mpsc::channel(8);
    let mut app = attached();
    assert!(!enter(&mut app, "/reload", &tx));
    rx.try_recv().unwrap();
    let (sender, receiver) = oneshot::channel();
    app.reload.as_mut().unwrap().client = Client::Reading(receiver);
    answer(&mut app);
    assert!(
        !app.poll_reload(&tx),
        "the terminal's files are still being read"
    );
    let config = tempfile::tempdir().unwrap();
    assert!(sender.send(client_load(config.path(), None)).is_ok());
    assert!(app.poll_reload(&tx));
    assert!(std::mem::take(&mut app.query_colors));
    while rx.try_recv().is_ok() {}

    // A read that stopped changes nothing of the terminal's, and the reload
    // still ends.
    assert!(!enter(&mut app, "/reload", &tx));
    rx.try_recv().unwrap();
    let (sender, receiver) = oneshot::channel::<ClientLoad>();
    app.reload.as_mut().unwrap().client = Client::Reading(receiver);
    drop(sender);
    answer(&mut app);
    assert!(app.poll_reload(&tx));
    assert_eq!(lines(&mut app), [RELOADED]);
    assert!(!app.query_colors);
}

/// The expanded listing's rows from `[Theme conflicts]` on, for theme files
/// loaded from `root` with `--theme` paths `cli`.
fn theme_conflicts(root: &Path, cli: &[PathBuf]) -> Vec<String> {
    let options = Presentation {
        theme_paths: cli.to_vec(),
        ..Presentation::default()
    };
    let load = client_load_with(root, None, &options, &[]);
    let mut app = attached();
    app.client_resources = load.resources;
    app.startup_expanded = true;
    let rows = text(app.loaded_resources(200));
    let start = rows
        .iter()
        .position(|row| row == "[Theme conflicts]")
        .unwrap_or_else(|| panic!("{rows:#?}"));
    rows[start..].to_vec()
}

#[test]
fn theme_conflicts_list_collisions_then_failed_paths_with_their_sources() {
    let root = tempfile::tempdir().unwrap();
    // The config directory is read at its real path.
    let root = root.path().canonicalize().unwrap();
    let dir = root.join("themes");
    // Theme names are drawn without the terminal sequences they may hold.
    let name = "e\u{1b}]52;c;aGk=\u{7}vil";
    let mut document: serde_json::Value = serde_json::from_str(BUILTINS[0].1).unwrap();
    document["name"] = name.into();
    std::fs::create_dir_all(&dir).unwrap();
    let winner = dir.join("a.json");
    let loser = root.join("flag.json");
    let broken = dir.join("broken.json");
    std::fs::write(&winner, document.to_string()).unwrap();
    std::fs::write(&loser, document.to_string()).unwrap();
    std::fs::write(&broken, "{").unwrap();
    let rows = theme_conflicts(&root, std::slice::from_ref(&loser));
    assert!(rows.iter().all(|row| !row.contains('\u{1b}')), "{rows:?}");
    assert_eq!(
        rows[..4],
        [
            "[Theme conflicts]".to_owned(),
            "  \"evil\" collision:".into(),
            format!("    ✓ auto (user) {}", winner.display()),
            // A path is labelled only at a theme that loaded.
            format!("    ✗ {} (skipped)", loser.display()),
        ]
    );
    assert_eq!(rows[4], format!("  {}", broken.display()));
    assert!(
        rows[5].starts_with(&format!("    Failed to parse theme {}: ", broken.display())),
        "{}",
        rows[5]
    );
}

#[test]
fn theme_paths_reach_the_terminal_without_escape_sequences() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let dir = root.join("e\u{1b}]52;c;aGk=\u{7}vil");
    std::fs::create_dir_all(&dir).unwrap();
    let broken = dir.join("broken.json");
    std::fs::write(&broken, "{").unwrap();
    let rows = theme_conflicts(&root, std::slice::from_ref(&broken));
    assert!(
        rows.iter()
            .all(|row| !row.contains('\u{1b}') && !row.contains('\u{7}')),
        "{rows:?}"
    );
    let shown = root.join("evil/broken.json");
    assert_eq!(rows[1], format!("  {}", shown.display()));
    assert!(
        rows[2].starts_with(&format!("    Failed to parse theme {}: ", shown.display())),
        "{rows:?}"
    );
}

#[test]
fn a_theme_file_loaded_twice_labels_its_skipped_copy_too() {
    let root = tempfile::tempdir().unwrap();
    // The config directory is read at its real path.
    let root = root.path().canonicalize().unwrap();
    let dir = root.join("themes");
    theme_file(&dir, "twice", "#00ff88");
    let file = dir.join("twice.json");
    // The theme directory loads it, and `--theme` naming the directory loads
    // it again.
    assert_eq!(
        theme_conflicts(&root, &[dir])[..4],
        [
            "[Theme conflicts]".to_owned(),
            "  \"twice\" collision:".into(),
            format!("    ✓ auto (user) {}", file.display()),
            format!("    ✗ auto (user) {} (skipped)", file.display()),
        ]
    );
}

#[test]
fn a_bad_keybinding_reload_keeps_the_previous_map_and_replaces_diagnostics() {
    let config = tempfile::tempdir().unwrap();
    let file = config.path().join("keybindings.toml");
    let (tx, _rx) = mpsc::channel(24);
    let mut app = attached();
    let apply = |app: &mut App, contents: &str| {
        std::fs::write(&file, contents).unwrap();
        reload_with(app, &tx, client_load(config.path(), None));
        answer(app);
        assert!(app.poll_reload(&tx));
    };
    apply(
        &mut app,
        "\"app.exit\" = \"ctrl+q\"\n\"app.tools.expand\" = \"f4\"",
    );
    assert_eq!(exit_keys(&app), ["ctrl+q"]);
    assert!(
        app.settings_themes()
            .keybindings
            .ends_with("keybindings.toml")
    );
    apply(&mut app, "\"app.exit\" = [");
    assert_eq!(exit_keys(&app), ["ctrl+q"]);
    assert!(
        app.settings_themes()
            .keybindings
            .ends_with("keybindings.toml (1 issue)")
    );
    let collapsed = text(app.loaded_resources(200));
    assert!(
        collapsed
            .iter()
            .any(|row| row == " 1 problem loading keybindings · f4 for details"),
        "{collapsed:?}"
    );
    assert!(!collapsed.iter().any(|row| row.contains("keybindings.toml")));
    app.startup_expanded = true;
    let rows = text(app.loaded_resources(200));
    let at = rows
        .iter()
        .position(|row| row == "[Keybinding issues]")
        .unwrap();
    assert!(rows[at + 1].ends_with("keybindings.toml"));
    assert!(rows[at + 2].contains("line 1 column"), "{rows:?}");
    apply(
        &mut app,
        "\"unknown.action\" = \"f2\"\n\"another.action\" = \"f3\"",
    );
    assert_eq!(exit_keys(&app), ["ctrl+d"]);
    assert!(
        app.settings_themes()
            .keybindings
            .ends_with("keybindings.toml (2 issues)")
    );
    let rows = text(app.loaded_resources(200));
    assert_eq!(
        rows.iter()
            .filter(|row| row.contains("unknown keybinding action"))
            .count(),
        2
    );
    apply(&mut app, "\"app.exit\" = \"f1\"");
    assert_eq!(exit_keys(&app), ["f1"]);
    assert!(
        !text(app.loaded_resources(200))
            .iter()
            .any(|row| row == "[Keybinding issues]")
    );
}

#[test]
fn a_reload_replaces_the_theme_conflicts_in_the_listing() {
    let config = tempfile::tempdir().unwrap();
    let (tx, _rx) = mpsc::channel(8);
    let mut app = attached();
    std::fs::create_dir_all(config.path().join("themes")).unwrap();
    std::fs::write(config.path().join("themes/broken.json"), "{").unwrap();
    let client = client_load(config.path(), None);
    reload_with(&mut app, &tx, client);
    answer(&mut app);
    assert!(app.poll_reload(&tx));
    let count = " 1 problem loading themes · ctrl+o for details";
    let rows = text(app.loaded_resources(200));
    assert!(rows.iter().any(|row| row == count), "{rows:#?}");
    app.startup_expanded = true;
    let rows = text(app.loaded_resources(200));
    let section = rows
        .iter()
        .position(|row| row == "[Theme conflicts]")
        .unwrap_or_else(|| panic!("{rows:#?}"));
    assert!(rows[section + 1].ends_with("themes/broken.json"));

    // Once the file is fixed, the section and its count go.
    std::fs::remove_file(config.path().join("themes/broken.json")).unwrap();
    let client = client_load(config.path(), None);
    reload_with(&mut app, &tx, client);
    answer(&mut app);
    assert!(app.poll_reload(&tx));
    for expanded in [true, false] {
        app.startup_expanded = expanded;
        assert!(
            !text(app.loaded_resources(200))
                .iter()
                .any(|row| row == "[Theme conflicts]" || row == count)
        );
    }
}
