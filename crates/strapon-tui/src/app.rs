mod render;

use crate::{
    LaunchMode, TuiError,
    editor::Editor,
    network::{self, Action, PickerRow, Update},
    terminal::TerminalGuard,
    transcript::{Transcript, safe_text},
};
use crossterm::event::{
    Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind,
};
use futures_util::StreamExt;
use std::{collections::HashMap, path::PathBuf, time::Duration};
use strapon_runtime::RuntimePaths;
use strapon_types::*;
use tokio::sync::mpsc;

const COMMANDS: &[&str] = &[
    "/help",
    "/rename",
    "/new",
    "/resume",
    "/pause",
    "/run-resume",
    "/session",
    "/older",
    "/latest",
    "/quit",
];

pub(crate) async fn run(paths: RuntimePaths, mode: LaunchMode) -> Result<(), TuiError> {
    tokio::time::timeout(Duration::from_secs(2), strapon_runtime::Client::connect(&paths))
        .await
        .map_err(|_| TuiError::Message("daemon connection timed out; start strapon daemon run --endpoint URL in another terminal".into()))?
        .map_err(|error| TuiError::Message(format!("{error}; start strapon daemon run --endpoint URL in another terminal")))?;
    let mut terminal = TerminalGuard::enter()?;
    let (actions, action_rx) = mpsc::channel(16);
    let (updates, mut update_rx) = mpsc::channel(8);
    let worker = tokio::spawn(network::work(paths, mode, action_rx, updates));
    struct Worker(tokio::task::JoinHandle<()>);
    impl Drop for Worker {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let _worker = Worker(worker);
    let mut app = App::default();
    let mut events = EventStream::new();
    let mut draw = tokio::time::interval(Duration::from_millis(33));
    draw.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut dirty = true;
    loop {
        tokio::select! {
            event = events.next() => match event {
                Some(Ok(Event::Key(key))) if key.kind != KeyEventKind::Release => {
                    if app.key(key, &actions) { break; }
                    dirty = true;
                }
                Some(Ok(Event::Paste(text))) => { app.insert(&text); dirty = true; }
                Some(Ok(Event::Mouse(mouse))) => { match mouse.kind { MouseEventKind::ScrollUp => app.scroll = app.scroll.saturating_add(3), MouseEventKind::ScrollDown => app.scroll = app.scroll.saturating_sub(3), _ => {} }; dirty = true; }
                Some(Ok(Event::Resize(_, _))) => dirty = true,
                Some(Err(error)) => return Err(error.into()),
                None => break,
                _ => {},
            },
            update = update_rx.recv() => match update { Some(update) => { app.update(update); dirty = true; }, None => return Err(TuiError::Message("terminal client worker stopped".into())) },
            _ = draw.tick(), if dirty => { terminal.terminal.draw(|frame| app.draw(frame))?; dirty = false; },
        }
    }
    Ok(())
}

#[derive(Default, PartialEq)]
enum Screen {
    #[default]
    Chat,
    Picker,
}

struct App {
    editor: Editor,
    transcript: Transcript,
    session: Option<Session>,
    branch: Option<Branch>,
    run: Option<Run>,
    preview: Option<TurnPreview>,
    rows: Vec<PickerRow>,
    selected: usize,
    screen: Screen,
    status: String,
    pending: bool,
    scroll: usize,
    thinking: bool,
    tools: bool,
    older: bool,
    drafts: HashMap<SessionId, String>,
    switching: bool,
    model: Option<String>,
    usage: Option<TokenUsage>,
}

impl Default for App {
    fn default() -> Self {
        let mut transcript = Transcript::new();
        transcript.set_visibility(false, false);
        Self {
            editor: Editor::new(),
            transcript,
            session: None,
            branch: None,
            run: None,
            preview: None,
            rows: Vec::new(),
            selected: 0,
            screen: Screen::Chat,
            status: "Connecting to daemon...".into(),
            pending: false,
            scroll: 0,
            thinking: false,
            tools: false,
            older: false,
            drafts: HashMap::new(),
            switching: false,
            model: None,
            usage: None,
        }
    }
}

impl App {
    fn update(&mut self, update: Update) {
        match update {
            Update::Attached {
                session,
                branch,
                nodes,
                run,
            } => {
                self.model = None;
                self.usage = None;
                self.observe_messages(&nodes);
                let draft = self.drafts.remove(&session.id).unwrap_or_default();
                let _ = self.editor.set_text(&draft);
                self.session = Some(session);
                self.branch = Some(branch);
                self.run = run;
                self.transcript.replace(&nodes);
                self.preview = None;
                self.screen = Screen::Chat;
                self.scroll = 0;
                self.older = false;
                self.pending = false;
                self.status = "Attached. /quit detaches; Esc pauses active work.".into();
                self.switching = false;
            }
            Update::History {
                branch,
                nodes,
                older,
            } => {
                if !older {
                    self.observe_messages(&nodes);
                }
                self.branch = Some(branch);
                self.transcript.replace(&nodes);
                self.older = older;
                self.scroll = 0;
                if older {
                    self.status = "Older history page. /older continues backward; /latest returns to the live tail.".into();
                }
            }
            Update::Session(session) => self.session = Some(session),
            Update::Branch(branch) => self.branch = Some(branch),
            Update::Run(run) => {
                if run
                    .as_ref()
                    .is_none_or(|run| !matches!(run.state, RunState::Running | RunState::Waiting))
                {
                    self.preview = None;
                }
                self.run = run;
            }
            Update::Preview(preview) => {
                if self.run.as_ref().is_some_and(|run| {
                    run.lease() == preview.lease
                        && matches!(run.state, RunState::Running | RunState::Waiting)
                }) {
                    self.preview = Some(preview);
                }
            }
            Update::Picker(rows) => {
                self.rows = rows;
                self.selected = 0;
                self.screen = Screen::Picker;
                self.editor.set_text("").expect("empty input");
                self.status =
                    "Search chats. Enter attaches without starting a turn; Esc returns.".into();
                self.pending = false;
                self.switching = false;
            }
            Update::Accepted => {
                self.pending = false;
                self.status = "Command accepted.".into();
            }
            Update::Error { message, draft } => {
                self.pending = false;
                self.switching = false;
                self.status = safe_text(&message);
                if let Some(text) = draft {
                    if self.editor.is_empty() {
                        let _ = self.editor.set_text(&text);
                    } else {
                        self.editor.record_history(&text);
                        self.status
                            .push_str(" Previous prompt kept in input history (Alt-Up).");
                    }
                }
            }
            Update::Status(status) => self.status = safe_text(&status),
        }
    }

    fn observe_messages(&mut self, nodes: &[ConversationNode]) {
        for node in nodes.iter().rev() {
            if let NodePayload::Message(message) = &node.payload
                && message.role == Role::Assistant
            {
                self.model = message.model.clone();
                self.usage = message.usage.clone();
                break;
            }
        }
    }

    fn save_draft(&mut self) -> bool {
        if let Some(session) = &self.session {
            let text = self.editor.text();
            if text.is_empty() || text.starts_with("/new") || text.starts_with("/resume") {
                self.drafts.remove(&session.id);
                return true;
            }
            let other_bytes: usize = self
                .drafts
                .iter()
                .filter(|(id, _)| **id != session.id)
                .map(|(_, text)| text.len())
                .sum();
            if other_bytes.saturating_add(text.len()) > 8 * 1024 * 1024
                || (self.drafts.len() >= 32 && !self.drafts.contains_key(&session.id))
            {
                self.status = "Draft cache is full (8 MiB/32 chats); save or clear this draft before switching.".into();
                return false;
            }
            self.drafts.insert(session.id, text.to_owned());
        }
        true
    }

    fn insert(&mut self, text: &str) {
        if self.switching {
            self.status = "Opening chat; input was not inserted.".into();
            return;
        }
        if self.screen == Screen::Picker
            && self.editor.text().len().saturating_add(text.len()) > 1024
        {
            self.status = "Search query exceeds 1024 bytes; paste was not inserted.".into();
            return;
        }
        if let Err(error) = self.editor.insert(text) {
            self.status = error.to_string();
        }
        if self.screen == Screen::Picker {
            self.selected = 0;
        }
    }

    fn send(&mut self, actions: &mpsc::Sender<Action>, action: Action) -> bool {
        let switching = matches!(
            action,
            Action::New { .. } | Action::Attach(_) | Action::Picker
        );
        if switching && self.screen == Screen::Chat && !self.save_draft() {
            return false;
        }
        match actions.try_send(action) {
            Ok(()) => {
                self.switching |= switching;
                true
            }
            Err(_) => {
                self.status = "Client queue is busy; try again shortly.".into();
                false
            }
        }
    }

    fn pause(&mut self, actions: &mpsc::Sender<Action>) {
        if let Some(run) = &self.run
            && matches!(run.state, RunState::Running | RunState::Waiting)
        {
            self.send(actions, Action::Pause(run.lease()));
            self.status = "Requesting pause; waiting for tool cleanup.".into();
            return;
        }
        self.status = "No active turn to pause. /quit detaches.".into();
    }

    fn key(&mut self, key: KeyEvent, actions: &mpsc::Sender<Action>) -> bool {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        if self.switching && !matches!(key.code, KeyCode::Char('q' | 'c' | 'd')) {
            self.status = "Opening chat; your draft is preserved.".into();
            return false;
        }
        match key.code {
            KeyCode::Char('q') if control => return true,
            KeyCode::Char('d') if control && self.editor.is_empty() => return true,
            KeyCode::Char('c') if control => self.pause(actions),
            KeyCode::Esc if self.screen == Screen::Picker && self.session.is_some() => {
                self.screen = Screen::Chat;
                let draft = self
                    .session
                    .as_ref()
                    .and_then(|session| self.drafts.remove(&session.id))
                    .unwrap_or_default();
                let _ = self.editor.set_text(&draft);
            }
            KeyCode::Esc => self.pause(actions),
            KeyCode::Char('r') if control => {
                self.send(actions, Action::Picker);
            }
            KeyCode::Char('t') if control => {
                self.thinking = !self.thinking;
                self.transcript.set_visibility(self.thinking, self.tools);
            }
            KeyCode::Char('o') if control => {
                self.tools = !self.tools;
                self.transcript.set_visibility(self.thinking, self.tools);
            }
            KeyCode::PageUp => self.scroll = self.scroll.saturating_add(12),
            KeyCode::PageDown => self.scroll = self.scroll.saturating_sub(12),
            KeyCode::Enter if alt || key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.insert("\n")
            }
            KeyCode::Char('j') if control => self.insert("\n"),
            KeyCode::Enter if self.screen == Screen::Picker => {
                let id = self
                    .filtered_rows()
                    .get(self.selected)
                    .map(|row| row.session.id);
                if let Some(id) = id {
                    self.send(actions, Action::Attach(id));
                }
            }
            KeyCode::Enter => {
                if self.submit(actions) {
                    return true;
                }
            }
            KeyCode::Up if self.screen == Screen::Picker => {
                self.selected = self.selected.saturating_sub(1)
            }
            KeyCode::Down if self.screen == Screen::Picker => {
                self.selected =
                    (self.selected + 1).min(self.filtered_rows().len().saturating_sub(1))
            }
            KeyCode::Up if alt => self.editor.history_previous(),
            KeyCode::Down if alt => self.editor.history_next(),
            KeyCode::Up => self.editor.up(),
            KeyCode::Down => self.editor.down(),
            KeyCode::Left => self.editor.left(),
            KeyCode::Right => self.editor.right(),
            KeyCode::Home => self.editor.home(),
            KeyCode::End => self.editor.end(),
            KeyCode::Backspace => self.editor.backspace(),
            KeyCode::Delete => self.editor.delete(),
            KeyCode::Tab => self.complete(),
            KeyCode::Char(ch) if !control && !alt => self.insert(&ch.to_string()),
            _ => {}
        }
        false
    }

    fn submit(&mut self, actions: &mpsc::Sender<Action>) -> bool {
        if self.pending {
            self.status = "Waiting for the command receipt; your draft is preserved.".into();
            return false;
        }
        let text = self.editor.text().to_owned();
        if text.trim().is_empty() {
            return false;
        }
        if text.starts_with('/') {
            return self.command(&text, actions);
        }
        if self
            .run
            .as_ref()
            .is_some_and(|run| !run.state.is_terminal())
        {
            self.status = "This chat owns an unfinished turn. Wait for completion, or use /pause and /run-resume. Your draft is preserved.".into();
            return false;
        }
        let (Some(session), Some(branch)) = (self.session.clone(), self.branch.clone()) else {
            self.status = "Attach or create a chat before sending a prompt.".into();
            return false;
        };
        if self.send(
            actions,
            Action::Submit {
                session,
                branch,
                text: text.clone(),
            },
        ) {
            self.editor.record_history(&text);
            self.editor.take();
            self.pending = true;
            self.scroll = 0;
            self.status = "Submitting prompt...".into();
        }
        false
    }

    fn command(&mut self, text: &str, actions: &mpsc::Sender<Action>) -> bool {
        let (command, argument) = text
            .split_once(char::is_whitespace)
            .map_or((text, ""), |(a, b)| (a, b.trim()));
        match command {
            "/quit" => return true,
            "/help" => {
                self.status = "Commands: /rename NAME, /new, /resume [ID], /pause, /run-resume, /session, /older, /latest, /quit. Ctrl-T reasoning; Ctrl-O tools; Alt-Enter newline; Alt-Up history.".into();
            }
            "/rename" => {
                if argument.is_empty() {
                    self.status = "Usage: /rename chat name".into();
                    return false;
                }
                if let Some(session) = self.session.clone() {
                    self.pending = self.send(
                        actions,
                        Action::Rename {
                            session,
                            name: argument.into(),
                        },
                    );
                }
            }
            "/new" => {
                let cwd = match self.session.as_ref() {
                    Some(session) => PathBuf::from(&session.cwd),
                    None => match std::env::current_dir() {
                        Ok(cwd) => cwd,
                        Err(error) => {
                            self.status =
                                format!("Current project directory is unavailable: {error}");
                            return false;
                        }
                    },
                };
                self.pending = self.send(actions, Action::New { cwd, prompt: None });
            }
            "/resume" if argument.is_empty() => {
                self.send(actions, Action::Picker);
            }
            "/resume" => match argument.parse() {
                Ok(id) => {
                    self.send(actions, Action::Attach(id));
                }
                Err(_) => {
                    self.status = "Expected a session ID. /resume opens the picker.".into();
                    return false;
                }
            },
            "/pause" => self.pause(actions),
            "/run-resume" => {
                if let Some(run) = self.run.clone().filter(|run| {
                    matches!(
                        run.state,
                        RunState::Paused | RunState::Blocked | RunState::Interrupted
                    )
                }) {
                    self.pending = self.send(actions, Action::Resume(run));
                } else {
                    self.status = "No paused, blocked, or interrupted run to resume.".into();
                }
            }
            "/session" => {
                self.status = self
                    .session
                    .as_ref()
                    .map(|session| format!("{} | {}", session.id, safe_text(&session.cwd)))
                    .unwrap_or_else(|| "No chat attached.".into());
            }
            "/older" => {
                if let Some(id) = self.transcript.oldest_id() {
                    self.send(actions, Action::Older(id));
                }
            }
            "/latest" => {
                self.send(actions, Action::Latest);
            }
            _ => {
                self.status = format!("Unknown command {command}. /help lists available commands.");
                return false;
            }
        }
        self.editor.record_history(text);
        self.editor.take();
        false
    }

    fn complete(&mut self) {
        let text = self.editor.text();
        if self.editor.cursor() != text.len() {
            self.status = "Move to the end of a command to complete it.".into();
            return;
        }
        if text.starts_with('/') && !text.contains(char::is_whitespace) {
            let matches = COMMANDS
                .iter()
                .filter(|command| command.starts_with(text))
                .copied()
                .collect::<Vec<_>>();
            if matches.len() == 1 {
                let _ = self.editor.set_text(&format!("{} ", matches[0]));
            } else {
                self.status = matches.join("  ");
            }
        } else {
            self.status = "Tab completes slash commands.".into();
        }
    }

    fn filtered_rows(&self) -> Vec<&PickerRow> {
        let query = self.editor.text().to_lowercase();
        self.rows
            .iter()
            .filter(|row| {
                query.is_empty()
                    || row.session.name.to_lowercase().contains(&query)
                    || row.session.cwd.to_lowercase().contains(&query)
                    || row.session.id.to_string().contains(&query)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    fn attached() -> App {
        let session_id = SessionId::new();
        let branch_id = BranchId::new();
        let mut app = App::default();
        app.update(Update::Attached {
            session: Session {
                id: session_id,
                root_id: session_id,
                parent_id: None,
                cwd: "/project with spaces".into(),
                name: "A chat".into(),
                environment: None,
                active_branch: branch_id,
                metadata_revision: 3,
                created_at: 1,
                updated_at: 2,
                archived: false,
            },
            branch: Branch {
                id: branch_id,
                session_id,
                head: None,
                context_revision: 8,
            },
            nodes: Vec::new(),
            run: None,
        });
        app
    }
    fn running(app: &App) -> Run {
        Run {
            id: RunId::new(),
            session_id: app.session.as_ref().unwrap().id,
            branch_id: app.branch.as_ref().unwrap().id,
            epoch: 4,
            state: RunState::Running,
            reason: None,
            pause_requested: false,
            pause_reason: None,
        }
    }
    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    #[test]
    fn submitting_preserves_exact_multiline_input_and_current_revision() {
        let mut app = attached();
        let (tx, mut rx) = mpsc::channel(2);
        app.editor.set_text("  λ task\nline two\n").unwrap();
        assert!(!app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx));
        let Action::Submit {
            session,
            branch,
            text,
        } = rx.try_recv().unwrap()
        else {
            panic!()
        };
        assert_eq!(text, "  λ task\nline two\n");
        assert_eq!(session.metadata_revision, 3);
        assert_eq!(branch.context_revision, 8);
        assert!(app.editor.is_empty());
        assert!(app.pending);
        app.editor.set_text("another draft").unwrap();
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
        assert!(rx.try_recv().is_err());
        assert_eq!(app.editor.text(), "another draft");
        app.update(Update::Error {
            message: "conflict".into(),
            draft: Some(text.clone()),
        });
        assert_eq!(app.editor.text(), "another draft");
        app.editor.history_previous();
        assert_eq!(app.editor.text(), text);
    }

    #[test]
    fn detach_never_pauses_but_abort_targets_the_observed_epoch() {
        let mut app = attached();
        let run = running(&app);
        app.run = Some(run.clone());
        let (tx, mut rx) = mpsc::channel(4);
        assert!(app.key(key(KeyCode::Char('q'), KeyModifiers::CONTROL), &tx));
        assert!(rx.try_recv().is_err());
        assert!(!app.key(key(KeyCode::Char('c'), KeyModifiers::CONTROL), &tx));
        let Action::Pause(lease) = rx.try_recv().unwrap() else {
            panic!()
        };
        assert_eq!(lease, run.lease());
        app.editor.set_text("still needed").unwrap();
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
        assert!(rx.try_recv().is_err());
        assert_eq!(app.editor.text(), "still needed");
    }

    #[test]
    fn rename_only_emits_metadata_command_and_picker_preserves_draft() {
        let mut app = attached();
        let (tx, mut rx) = mpsc::channel(4);
        app.editor.set_text("/rename λ renamed").unwrap();
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
        let Action::Rename { session, name } = rx.try_recv().unwrap() else {
            panic!()
        };
        assert_eq!(name, "λ renamed");
        assert_eq!(session.metadata_revision, 3);
        app.update(Update::Accepted);
        app.editor.set_text("unfinished\nλ draft").unwrap();
        app.key(key(KeyCode::Char('r'), KeyModifiers::CONTROL), &tx);
        assert!(matches!(rx.try_recv().unwrap(), Action::Picker));
        app.update(Update::Picker(Vec::new()));
        app.insert("search");
        app.key(key(KeyCode::Esc, KeyModifiers::NONE), &tx);
        assert_eq!(app.editor.text(), "unfinished\nλ draft");
    }

    #[test]
    fn renders_untrusted_labels_and_small_terminals_without_control_sequences() {
        let mut app = attached();
        app.session.as_mut().unwrap().name = "evil\x1b]52;c;secret\x07 title".into();
        app.status = "oops\x1b[2J cleaned".into();
        for (width, height) in [(4, 3), (40, 12), (100, 35)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal.draw(|frame| app.draw(frame)).unwrap();
            let contents = terminal
                .backend()
                .buffer()
                .content
                .iter()
                .map(|cell| cell.symbol())
                .collect::<String>();
            assert!(!contents.contains('\x1b'));
            assert!(!contents.contains('\x07'));
            assert!(!contents.contains("secret"));
        }
    }

    #[test]
    fn completed_run_rejects_stale_transient_preview() {
        let mut app = attached();
        let mut run = running(&app);
        run.state = RunState::Completed;
        app.run = Some(run.clone());
        app.update(Update::Preview(TurnPreview {
            lease: run.lease(),
            stream_id: "old".into(),
            revision: 2,
            phase: TurnPhase::Generating,
            text: "stale".into(),
            thinking: String::new(),
            tools: Vec::new(),
            usage: TokenUsage::default(),
            truncated: false,
        }));
        assert!(app.preview.is_none());
    }
}
