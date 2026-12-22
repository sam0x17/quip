//! Anonymous chats belong to the connection that opens them. Entering
//! carries at most one explicit branch snapshot. Leaving starts an
//! independent client, with no way to restore a private draft there.
use super::{
    Action, App, Editor, LaunchMode,
    dialog::{Selector, SelectorKey},
};
use crate::network::TreeMutation;
use crossterm::event::KeyEvent;
use quip_types::{Branch, SessionId};
use std::path::PathBuf;
use tokio::sync::mpsc;

pub(super) const NOTICE: &str = "Anonymous chat · Quip keeps this chat in memory and discards it on exit or disconnect. File changes persist. External tools and model providers may retain data.";
pub(super) const UNAVAILABLE: &str =
    "Unavailable in anonymous chats. /new or /resume discards this chat and opens another.";

#[derive(Default)]
pub(super) struct State {
    pub(super) prompt: Option<Prompt>,
    pub(super) id: Option<SessionId>,
    pub(super) next: Option<LaunchMode>,
    pub(super) lost: bool,
    pub(super) wait_since_ms: Option<u64>,
}

impl State {
    pub(super) fn active(&self) -> bool {
        self.id.is_some()
    }
}

pub(super) struct Prompt {
    pub(super) selector: Selector,
    source: Branch,
    cwd: PathBuf,
}

impl App {
    pub(super) fn anonymous_command(&mut self, actions: &mpsc::Sender<Action>) -> bool {
        if self.anonymous.active() {
            return self.command_error("This chat is already anonymous.");
        }
        if self.defer_chat_switch() {
            return false;
        }
        let cwd = self.session.as_ref().map_or_else(
            || self.launch_cwd.clone(),
            |session| PathBuf::from(session.effective_cwd()),
        );
        self.input.menu.close();
        // Until the daemon accepts, the draft belongs to the source chat.
        // Anonymous entry clears the editor and all caches together.
        self.editor.finish_command();
        if let Some(source) = self.branch.clone()
            && (source.head.is_some() || !self.nodes.is_empty())
        {
            self.anonymous.prompt = Some(Prompt {
                selector: Selector::new(
                    "Open an anonymous chat?",
                    vec!["Start empty".into(), "Copy current context".into(), "Cancel".into()],
                ).with_description("The original chat stays unchanged. This copy disappears on exit or disconnect. File changes persist."),
                source,
                cwd,
            });
            self.status.clear();
        } else {
            self.start_anonymous(actions, cwd, None);
        }
        false
    }

    pub(super) fn anonymous_key(&mut self, key: KeyEvent, actions: &mpsc::Sender<Action>) {
        let Some(mut prompt) = self.anonymous.prompt.take() else {
            return;
        };
        match prompt.selector.key_with(key, &self.keymap) {
            SelectorKey::Confirm => {
                let source = match prompt.selector.selected_index() {
                    0 => None,
                    1 => Some(prompt.source),
                    _ => return,
                };
                self.start_anonymous(actions, prompt.cwd, source);
            }
            SelectorKey::Cancel => {}
            other => {
                if other == SelectorKey::ToggleTools {
                    self.toggle_tool_output();
                }
                self.anonymous.prompt = Some(prompt);
            }
        }
    }

    fn start_anonymous(
        &mut self,
        actions: &mpsc::Sender<Action>,
        cwd: PathBuf,
        source: Option<Branch>,
    ) {
        if self.send(actions, Action::Anonymous { cwd, source }) {
            self.pending = true;
            self.status = "Opening anonymous chat…".into();
        }
    }

    pub(super) fn anonymous_opened(&mut self, id: SessionId) {
        self.fresh = Default::default();
        self.anonymous.id = Some(id);
        self.anonymous.prompt = None;
        self.ephemeral = true;
        self.history_cells = Default::default();
        self.input = Default::default();
        self.editor = Editor::new();
        self.attachments = Default::default();
        self.drafts.clear();
        self.saved_queue_sources.clear();
        self.submitted_queue_source = None;
        self.pause_restore = None;
        self.search = None;
        self.reset_selection();
        self.patches = Default::default();
        self.prefetch = None;
        self.input_queue = None;
    }

    /// A switch must never reuse a private worker or hand it another
    /// session. Only the explicit destination can leave this client.
    pub(super) fn anonymous_transition(&mut self, action: &Action) -> Option<bool> {
        let next = match action {
            Action::New { prompt: None, .. } => LaunchMode::New {
                cwd: self.launch_cwd.clone(),
                ephemeral: false,
                initial_prompt: None,
            },
            Action::Picker => LaunchMode::Resume {
                session: None,
                initial_prompt: None,
            },
            Action::Attach(id) if self.anonymous.id != Some(*id) => LaunchMode::Resume {
                session: Some(*id),
                initial_prompt: None,
            },
            Action::New { .. }
            | Action::Attach(_)
            | Action::AttachAgent(_)
            | Action::Anonymous { .. }
            | Action::ApplyTree {
                mutation: TreeMutation::Fork(_) | TreeMutation::Clone,
                ..
            }
            | Action::Move { .. }
            | Action::Delete { .. }
            | Action::Import { .. }
            | Action::CommitImport
            | Action::Export { .. }
            | Action::AnswerDirectory { .. } => {
                self.status = UNAVAILABLE.into();
                return Some(false);
            }
            _ => return None,
        };
        if self.defer_chat_switch() {
            return Some(false);
        }
        self.anonymous.next = Some(next);
        self.switching = true;
        Some(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        app::tests::{attached, key, running},
        editor::QueuedText,
        network::Update,
    };
    use crossterm::event::{Event, KeyCode, KeyModifiers};
    use quip_types::NodeId;

    fn press(app: &mut App, code: KeyCode, tx: &mpsc::Sender<Action>) -> bool {
        app.key(key(code, KeyModifiers::NONE), tx)
    }

    fn command(app: &mut App, tx: &mpsc::Sender<Action>, name: &str) -> bool {
        app.editor.set_text(name).unwrap();
        app.refresh_completion();
        press(app, KeyCode::Enter, tx)
    }

    fn screen(app: &mut App) -> String {
        app.inline_document(146, 52)
            .into_iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn mark_anonymous(app: &mut App) {
        let mut session = app.session.clone().unwrap();
        session.id = SessionId::new();
        session.root_id = session.id;
        session.name = "private title".into();
        let mut branch = app.branch.clone().unwrap();
        branch.session_id = session.id;
        app.update(Update::AnonymousOpened(session.id));
        app.update(Update::Attached {
            session: Box::new(session),
            branch,
            ephemeral: true,
            nodes: Vec::new(),
            names: Default::default(),
            run: None,
            summaries: Vec::new(),
        });
    }

    #[test]
    fn anonymous_empty_switch_needs_no_prompt_or_saved_session() {
        assert!(crate::prompt_template_name("/anon").is_none());
        for attached in [true, false] {
            let mut app = if attached {
                crate::app::tests::attached()
            } else {
                App::default()
            };
            let (tx, mut rx) = mpsc::channel(2);
            assert!(!command(&mut app, &tx, "/anon"));
            assert!(app.switching && app.pending && app.anonymous.prompt.is_none());
            assert!(matches!(
                rx.try_recv(),
                Ok(Action::Anonymous { source: None, .. })
            ));
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    fn anonymous_picker_pins_the_displayed_revision_and_never_pauses_the_source() {
        for option in 0..4 {
            let mut app = attached();
            let (tx, mut rx) = mpsc::channel(3);
            app.branch.as_mut().unwrap().head = Some(NodeId::new());
            let source = app.branch.clone();
            app.run = Some(running(&app));
            assert!(!command(&mut app, &tx, "/anon"));
            assert!(app.dialog_open());
            let shown = screen(&mut app);
            assert!(shown.contains("Start empty") && shown.contains("Copy current context"));
            assert!(shown.contains("File changes persist"));
            app.event(Event::Paste("no paste".into()), &tx);
            assert!(app.editor.is_empty());
            assert!(rx.try_recv().is_err());
            app.branch.as_mut().unwrap().context_revision += 1;
            for _ in 0..option {
                assert!(!press(&mut app, KeyCode::Down, &tx));
            }
            let confirm = if option == 3 {
                KeyCode::Esc
            } else {
                KeyCode::Enter
            };
            assert!(!press(&mut app, confirm, &tx));
            assert!(!app.dialog_open());
            if option < 2 {
                let Ok(Action::Anonymous { source: actual, .. }) = rx.try_recv() else {
                    panic!("expected anonymous open")
                };
                assert_eq!(actual, if option == 1 { source } else { None });
            } else {
                assert!(!app.switching && !app.pending);
                assert!(!press(&mut app, KeyCode::Up, &tx));
                assert_eq!(app.editor.text().trim_end(), "/anon");
            }
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    fn recalled_anonymous_open_keeps_the_edit_until_the_daemon_accepts() {
        for (ask, result) in [
            (true, "cancel"),
            (true, "refuse"),
            (false, "refuse"),
            (true, "open"),
            (false, "open"),
        ] {
            let mut app = attached();
            let (tx, mut rx) = mpsc::channel(2);
            let saved = app.session.as_ref().unwrap().id;
            if ask {
                app.branch.as_mut().unwrap().head = Some(NodeId::new());
            }
            let file = quip_runtime::prompt::Attachment::text("[note]".into(), "snapshot".into());
            app.attachments.restore(saved, vec![file.clone()]);
            app.editor
                .set_draft("!review [note]", Some(QueuedText::Literal))
                .unwrap();
            app.editor.select(2, 2);
            app.editor.record_history("/anon");
            app.editor.record_history("newer");
            app.editor.history_previous();
            assert!(!press(&mut app, KeyCode::Up, &tx));
            assert_eq!(app.editor.text(), "/anon");
            assert!(!press(&mut app, KeyCode::Enter, &tx));
            assert_eq!(app.dialog_open(), ask);
            if result == "cancel" {
                assert!(!press(&mut app, KeyCode::Esc, &tx));
            } else {
                if ask {
                    assert!(!press(&mut app, KeyCode::Down, &tx));
                    assert!(!press(&mut app, KeyCode::Enter, &tx));
                }
                assert!(matches!(rx.try_recv(), Ok(Action::Anonymous { source, .. })
                    if source.is_some() == ask));
                if result == "open" {
                    mark_anonymous(&mut app);
                } else {
                    app.update(Update::Error {
                        message: "Source changed".into(),
                        draft: None,
                    });
                }
            }
            assert!(!app.pending && !app.switching && !app.dialog_open());
            if result == "open" {
                assert!(app.anonymous.active());
                app.editor.history_previous();
                assert!(app.editor.is_empty() && app.editor.queued.is_none());
                assert!(app.drafts.is_empty() && app.saved_queue_sources.is_empty());
                assert!(app.attachments.is_empty());
            } else {
                assert_eq!(app.session.as_ref().unwrap().id, saved);
                assert_eq!(app.editor.text(), "!review [note]");
                assert_eq!(app.editor.cursor(), 2);
                assert_eq!(app.editor.queued, Some(QueuedText::Literal));
                assert!(app.attachments.selected(saved, app.editor.text()) == vec![file]);
            }
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    fn anonymous_editor_and_exit_never_reuse_history_or_print_a_resume_hint() {
        let mut app = attached();
        let saved = app.session.as_ref().unwrap().id;
        app.editor.record_history("previous chat");
        app.editor.set_text("previous draft").unwrap();
        app.attachments.restore(
            saved,
            vec![quip_runtime::prompt::Attachment::text(
                "notes".into(),
                "text".into(),
            )],
        );
        assert!(app.save_draft());
        mark_anonymous(&mut app);
        app.editor.history_previous();
        assert!(app.editor.is_empty());
        assert!(app.drafts.is_empty() && app.attachments.selected(saved, "notes").is_empty());
        assert!(app.window_title().contains("anonymous"));
        assert!(!app.window_title().contains("private title"));
        let visible = screen(&mut app);
        assert!(visible.contains("File changes persist") && visible.contains("[anonymous"));
        app.editor.set_text("keep this private").unwrap();
        assert!(app.save_draft());
        assert!(app.drafts.is_empty());
        assert!(app.exit_document(120, 40).is_empty());
        app.write_debug_log();
        assert!(app.status.contains("disabled"));
        assert!(app.prepare_external_editor().is_err());
    }

    #[test]
    fn leaving_anonymous_keeps_the_draft_while_a_model_edit_is_pending() {
        use crate::app::tests::{chat_model_update, model_state, sent_change};
        let mut app = attached();
        mark_anonymous(&mut app);
        let mut state = model_state(&app);
        chat_model_update(&mut app, &state, None);
        let (tx, mut rx) = mpsc::channel(2);
        app.command("/effort low", &tx);
        let change = sent_change(&mut rx);
        let target = SessionId::new();
        let draft = format!("/resume {target}");
        assert!(!command(&mut app, &tx, &draft));
        assert_eq!(app.editor.text(), draft);
        assert!(app.anonymous.next.is_none() && !app.switching);
        state.preferences.revision += 1;
        state.display.thinking = "low".into();
        chat_model_update(&mut app, &state, Some(change));
        assert!(app.anonymous.next.is_none());
        assert!(!press(&mut app, KeyCode::Enter, &tx));
        assert!(matches!(
            app.anonymous.next,
            Some(LaunchMode::Resume { session: Some(id), .. }) if id == target
        ));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn anonymous_switch_has_no_old_worker_action_or_prompt() {
        let id = SessionId::new();
        let resume = format!("/resume {id}");
        for input in ["/new", "/resume", &resume, "/close"] {
            let mut app = attached();
            mark_anonymous(&mut app);
            let (tx, mut rx) = mpsc::channel(2);
            assert_eq!(command(&mut app, &tx, input), input == "/close");
            match (input, app.anonymous.next) {
                ("/close", None)
                | (
                    "/new",
                    Some(LaunchMode::New {
                        initial_prompt: None,
                        ..
                    }),
                ) => {}
                (
                    _,
                    Some(LaunchMode::Resume {
                        session,
                        initial_prompt: None,
                    }),
                ) => {
                    assert_eq!(session, (input == resume).then_some(id));
                }
                _ => panic!("wrong destination for {input}"),
            }
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    fn anonymous_refusal_preserves_the_original_chat_and_never_auto_submits() {
        let mut app = attached();
        let (tx, mut rx) = mpsc::channel(2);
        let saved = app.session.clone();
        assert!(!command(&mut app, &tx, "/anon"));
        assert!(matches!(rx.try_recv(), Ok(Action::Anonymous { .. })));
        app.update(Update::Error {
            message: "Source changed".into(),
            draft: None,
        });
        assert_eq!(app.session, saved);
        assert!(!app.ephemeral && !app.anonymous.active() && !app.pending && !app.switching);
        assert!(rx.try_recv().is_err());
    }
}
