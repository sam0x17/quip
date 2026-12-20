//! Entry points for the workspace's performance harness (`quip-bench`).
//!
//! Hidden and unstable: nothing outside the workspace's benchmarks should use
//! it, and it changes with the client it drives. [`HeadlessChat`] is the
//! terminal client's own state and drawing over ratatui's `TestBackend`,
//! without a terminal, palette probe or event stream. [`attach_headless`]
//! runs the client's real network worker against a daemon and draws a frame
//! for each update the worker delivers, calling [`Hooks`] around the attach
//! so a caller can bracket it, for example with allocation counters.
//!
//! `HeadlessChat::apply` and [`HeadlessChat::draw`] call the steps `app::run`
//! takes with an update and on a draw tick (`App::worker_update` and
//! `App::draw_tick`, in `app/steps.rs`), so a change to those steps reaches
//! the benchmarks too.
//! The methods that build `network::Update`s list every field; a change to
//! the update types must be made here as well, or the benchmarks and
//! allocation probes measure a frame the client no longer draws.

use super::{App, Screen, frame_trace::Frames, scroll::Scroll, search::Search, tree};
use crate::{
    LaunchMode, TerminalMode, TuiError,
    network::{self, Action, PickerRow, Update},
    terminal::{Inline, InlinePlan},
    transcript::AgentNames,
};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use quip_runtime::{Client, RuntimePaths};
use quip_types::{
    Branch, ClientAction, ConversationNode, Run, ServerResult, Session, SessionId, SessionTreePage,
    ToolSummary, TurnPreview,
};
use ratatui::{Terminal, backend::TestBackend, text::Line};
use std::time::{Duration, Instant};
use tokio::{sync::mpsc, task::JoinHandle};

/// Callbacks around a headless attach.
pub trait Hooks {
    /// Runs immediately before the network worker starts. The worker's first
    /// request, on the connection it opens, binds the chat (`BindSession`),
    /// or lists the first page of chats for a standalone picker.
    fn before_worker(&mut self) {}

    /// Runs after each frame. Returning `true` ends the wait with this frame.
    fn after_frame(&mut self, chat: &HeadlessChat) -> bool;
}

/// When the frames of one wait happened, from the start of the wait, and
/// what the worker delivered during it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Marks {
    /// Frames drawn, the last of which ended the wait.
    pub frames: u64,
    /// Updates the worker delivered.
    pub updates: u64,
    /// History nodes the worker delivered, in attach and history windows.
    pub nodes: u64,
    /// Those nodes' size as JSON, as the daemon sends them.
    pub node_bytes: u64,
    /// The first frame after the wait began.
    pub first_frame: Option<Duration>,
    /// The frame for which [`Hooks::after_frame`] returned `true`.
    pub done: Duration,
}

impl Marks {
    /// Counts the history nodes `update` delivers. Encoding into a counter
    /// allocates nothing, so a measured window is unchanged by it.
    fn count(&mut self, update: &Update) {
        let (Update::Attached { nodes, .. } | Update::History { nodes, .. }) = update else {
            return;
        };
        self.nodes += nodes.len() as u64;
        for node in nodes {
            let mut counter = ByteCounter(0);
            if serde_json::to_writer(&mut counter, node).is_ok() {
                self.node_bytes += counter.0;
            }
        }
    }
}

/// A writer that only counts what it is given.
struct ByteCounter(u64);

impl std::io::Write for ByteCounter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 += bytes.len() as u64;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A chat for the picker: what a picker row shows of it.
#[derive(Clone, Debug)]
pub struct PickerEntry {
    pub session: Session,
    pub first_prompt: Option<String>,
    pub message_count: u64,
}

/// Rendered transcript rows, as the fullscreen view and its search see them.
pub struct Rows(Vec<Line<'static>>);

impl Rows {
    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The rows' text, one line each.
    pub fn text(&self) -> String {
        lines_text(&self.0)
    }
}

/// Fullscreen transcript search (Ctrl+Shift+F) over a set of rows.
pub struct TranscriptSearch {
    search: Search,
    scroll: Scroll,
}

impl TranscriptSearch {
    /// An open search whose query is `query`.
    pub fn new(query: &str) -> Self {
        let mut search = Search::default();
        search.paste(query);
        Self {
            search,
            scroll: Scroll::default(),
        }
    }

    /// Types `ch` at the end of the query.
    pub fn push(&mut self, ch: char) {
        self.search
            .key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), None);
    }

    /// Deletes the query's last character.
    pub fn pop(&mut self) {
        self.search.key(
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
            Some(crate::keymap::Action::TuiEditorDeleteCharBackward),
        );
    }

    /// Searches `rows` as a frame does: the index is rebuilt only when the
    /// rows' text changed, and matched again only when the query did, after
    /// which the selected match is revealed. Returns whether revealing it
    /// scrolled the 40-row view.
    pub fn refresh(&mut self, rows: &Rows) -> bool {
        self.scroll.layout(rows.len(), 40);
        self.search.refresh(&rows.0, &mut self.scroll)
    }
}

/// The terminal client without a terminal.
pub struct HeadlessChat {
    app: App,
    terminal: Terminal<TestBackend>,
    /// The layout frames are drawn in. A standalone picker draws inline
    /// until a chat attaches, as `app::run` does.
    layout: TerminalMode,
    /// The layout once a chat is attached.
    chat_layout: TerminalMode,
    /// What a terminal in regular mode keeps of the inline frames, written
    /// to nowhere: the last document, which the next frame is planned
    /// against, and how many of its last rows are on the screen.
    inline_screen: Inline,
    /// The run loop's frame records, which an untraced client skips.
    trace: Frames,
    actions: mpsc::Sender<Action>,
    /// Actions sent while no worker runs, dropped after each event.
    unhandled: Option<mpsc::Receiver<Action>>,
    updates: Option<mpsc::Receiver<Update>>,
    worker: Option<JoinHandle<()>>,
    frames: u64,
}

impl Drop for HeadlessChat {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            worker.abort();
        }
    }
}

impl HeadlessChat {
    /// A fullscreen client of `width` by `height` cells with no chat and no
    /// worker. Chats, history and previews reach it through its methods.
    pub fn new(width: u16, height: u16) -> Self {
        Self::with_layout(width, height, TerminalMode::Fullscreen)
    }

    /// The same in `layout`: `Regular` draws the inline document that
    /// `--tui-mode=regular` writes.
    pub fn with_layout(width: u16, height: u16, layout: TerminalMode) -> Self {
        let (actions, unhandled) = mpsc::channel(16);
        let terminal =
            Terminal::new(TestBackend::new(width, height)).unwrap_or_else(|never| match never {});
        let app = App {
            fullscreen: layout == TerminalMode::Fullscreen,
            ..App::default()
        };
        Self {
            app,
            terminal,
            layout,
            chat_layout: layout,
            inline_screen: Inline::default(),
            trace: Frames::new(None),
            actions,
            unhandled: Some(unhandled),
            updates: None,
            worker: None,
            frames: 0,
        }
    }

    pub fn size(&self) -> (u16, u16) {
        let area = self.terminal.backend().buffer().area;
        (area.width, area.height)
    }

    /// Frames drawn so far.
    pub fn frames(&self) -> u64 {
        self.frames
    }

    /// Shows `session` with `nodes` (oldest first), as an attach does, with
    /// the display facts the daemon gives for their tool calls (`summaries`,
    /// oldest call first). No agent names are known.
    pub fn attach(
        &mut self,
        session: Session,
        branch: Branch,
        nodes: Vec<ConversationNode>,
        summaries: Vec<ToolSummary>,
    ) {
        self.apply(Update::Attached {
            ephemeral: false,
            session: Box::new(session),
            branch,
            nodes,
            run: None,
            summaries,
            names: AgentNames::new(),
        });
    }

    /// Replaces the history window, as the worker does after a commit, with
    /// the display facts of its tool calls.
    pub fn history(
        &mut self,
        branch: Branch,
        nodes: Vec<ConversationNode>,
        summaries: Vec<ToolSummary>,
    ) {
        self.apply(Update::History {
            branch,
            nodes,
            older: false,
            summaries,
            names: AgentNames::new(),
        });
    }

    /// The attached chat's active run.
    pub fn set_run(&mut self, run: Option<Run>) {
        self.apply(Update::Run(run));
    }

    /// One snapshot of the active turn's output.
    pub fn preview(&mut self, preview: TurnPreview) {
        self.apply(Update::Preview(preview));
    }

    /// Opens the picker on `entries`, every chat in scope as with Tab's
    /// "All" view.
    pub fn show_picker(&mut self, entries: Vec<PickerEntry>) {
        let rows = entries
            .into_iter()
            .map(|entry| PickerRow {
                ephemeral: false,
                session: entry.session,
                run: None,
                shell: None,
                goal: None,
                first_prompt: entry.first_prompt,
                message_count: entry.message_count,
                coordination: Default::default(),
            })
            .collect();
        self.apply(Update::Picker(rows));
        self.app.picker_all = true;
    }

    /// The picker rows the current query keeps, as a picker frame lists them.
    pub fn picker_matches(&self) -> usize {
        self.app.filtered_rows().len()
    }

    /// Whether the picker is open with the chats the worker listed.
    pub fn picker_shown(&self) -> bool {
        self.app.screen == Screen::Picker && !self.app.rows.is_empty()
    }

    /// Opens `/tree` on the attached chat, which asks the worker for its
    /// first page.
    pub fn request_tree(&mut self) {
        self.app.open_tree(tree::Mode::Tree, &self.actions);
        self.drain_unhandled();
    }

    /// Opens `/tree` on the attached chat with `page` as the daemon's answer.
    pub fn open_tree(&mut self, page: SessionTreePage) {
        self.request_tree();
        self.app.tree_page(page, None);
    }

    /// Whether `/tree` is open and its first page is in.
    pub fn tree_shown(&self) -> bool {
        self.app.tree.is_some() && !self.app.pending
    }

    /// Replaces the editor's draft, or the picker's query.
    pub fn set_draft(&mut self, text: &str) -> Result<(), TuiError> {
        self.app
            .editor
            .set_text(text)
            .map_err(|error| TuiError::Message(error.to_string()))
    }

    /// One key press. Returns whether the client would exit.
    pub fn key(&mut self, key: KeyEvent) -> bool {
        self.event(Event::Key(key))
    }

    /// Types `text` one key at a time.
    pub fn type_text(&mut self, text: &str) {
        for ch in text.chars() {
            self.key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
    }

    /// Backspace: deletes the character before the cursor.
    pub fn backspace(&mut self) -> bool {
        self.key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE))
    }

    /// A bracketed paste.
    pub fn paste(&mut self, text: &str) {
        self.event(Event::Paste(text.to_owned()));
    }

    /// Resizes the terminal. The next frame lays out at the new size.
    pub fn resize(&mut self, width: u16, height: u16) {
        self.terminal.backend_mut().resize(width, height);
        self.event(Event::Resize(width, height));
    }

    fn event(&mut self, event: Event) -> bool {
        let (exit, _) = self.app.event(event, &self.actions);
        self.drain_unhandled();
        exit
    }

    fn drain_unhandled(&mut self) {
        if let Some(unhandled) = &mut self.unhandled {
            while unhandled.try_recv().is_ok() {}
        }
    }

    /// `app::run`'s update arm.
    fn apply(&mut self, update: Update) {
        if matches!(update, Update::Attached { .. }) && self.layout != self.chat_layout {
            self.layout = self.chat_layout;
            self.app.fullscreen = self.layout == TerminalMode::Fullscreen;
        }
        self.app.worker_update(update, &self.actions);
        self.drain_unhandled();
    }

    /// Draws one frame, as `app::run`'s draw tick does when a frame is due:
    /// the fullscreen view, or the inline document compared with the
    /// previous one and written to a terminal that keeps nothing.
    pub fn draw(&mut self) {
        let (width, height) = self.size();
        let Self {
            app,
            terminal,
            layout,
            inline_screen,
            trace,
            actions,
            ..
        } = self;
        let drawn = app.draw_tick(actions, trace, true, |app, trace, dirty| {
            if *layout == TerminalMode::Regular {
                let size = ratatui::layout::Size::new(width, height);
                trace.draw_inline(app, size, dirty, |lines, links, images| {
                    inline_screen.draw_linked(
                        &mut std::io::sink(),
                        width,
                        height,
                        lines,
                        links,
                        images,
                    )?;
                    Ok(inline_screen.on_screen())
                })
            } else {
                trace
                    .draw(terminal, app, dirty)
                    .unwrap_or_else(|never| match never {});
                Ok(())
            }
        });
        if let Err(error) = drawn {
            unreachable!("a headless frame writes to nowhere: {error}");
        }
        self.drain_unhandled();
        self.frames += 1;
    }

    /// The inline document of the current state, as regular mode builds it
    /// each frame, and whether a terminal that shows the one drawn before
    /// would change, as regular mode plans it.
    pub fn inline_document(&mut self) -> (usize, bool) {
        let (width, height) = self.size();
        let (lines, links, images) = self.app.inline_frame(width, height);
        let changed = self
            .inline_screen
            .plan_linked(width, height, &lines, &links, &images)
            != InlinePlan::Unchanged;
        (lines.len(), changed)
    }

    /// The transcript's rendered rows at `width`.
    pub fn transcript_rows(&mut self, width: u16) -> Rows {
        Rows(self.app.transcript.rows(width).to_vec())
    }

    /// The text on screen after the last frame, one line per row. An inline
    /// frame shows its last rows.
    pub fn screen(&self) -> String {
        if self.layout == TerminalMode::Regular {
            let (_, height) = self.size();
            let document = self.inline_screen.document();
            let from = document.len().saturating_sub(usize::from(height));
            return lines_text(&document[from..]);
        }
        let buffer = self.terminal.backend().buffer();
        let mut text = String::new();
        for y in 0..buffer.area.height {
            if y > 0 {
                text.push('\n');
            }
            for x in 0..buffer.area.width {
                text.push_str(buffer[(x, y)].symbol());
            }
        }
        text
    }

    /// Whether `needle` is on screen after the last frame.
    pub fn screen_contains(&self, needle: &str) -> bool {
        self.screen().contains(needle)
    }

    /// Applies the worker's updates, drawing a frame after each, until
    /// `hooks` accepts a frame. Fails when the worker stops or `limit`
    /// passes first.
    pub async fn wait(
        &mut self,
        hooks: &mut dyn Hooks,
        limit: Duration,
    ) -> Result<Marks, TuiError> {
        let started = Instant::now();
        let deadline = tokio::time::Instant::now() + limit;
        let mut marks = Marks::default();
        loop {
            let update = self.next_update(deadline).await?;
            marks.count(&update);
            self.apply(update);
            marks.updates += 1;
            self.draw();
            marks.frames += 1;
            marks.first_frame.get_or_insert_with(|| started.elapsed());
            if hooks.after_frame(self) {
                marks.done = started.elapsed();
                return Ok(marks);
            }
        }
    }

    /// Applies the worker's updates, drawing after each, until none arrives
    /// for `quiet`. Returns how many there were. Fails when the worker stops
    /// or `limit` passes first.
    pub async fn settle(&mut self, quiet: Duration, limit: Duration) -> Result<u64, TuiError> {
        let deadline = tokio::time::Instant::now() + limit;
        let mut count = 0;
        loop {
            let next = tokio::time::Instant::now() + quiet;
            if next > deadline {
                return Err(TuiError::Message(
                    "the headless client did not settle in time".into(),
                ));
            }
            let Some(updates) = self.updates.as_mut() else {
                return Ok(count);
            };
            match tokio::time::timeout_at(next, updates.recv()).await {
                Err(_) => return Ok(count),
                Ok(None) => {
                    return Err(TuiError::Message("terminal client worker stopped".into()));
                }
                Ok(Some(update)) => {
                    self.apply(update);
                    self.draw();
                    count += 1;
                }
            }
        }
    }

    async fn next_update(&mut self, deadline: tokio::time::Instant) -> Result<Update, TuiError> {
        let updates = self
            .updates
            .as_mut()
            .ok_or_else(|| TuiError::Message("no worker runs for this client".into()))?;
        match tokio::time::timeout_at(deadline, updates.recv()).await {
            Ok(Some(update)) => Ok(update),
            Ok(None) => Err(TuiError::Message("terminal client worker stopped".into())),
            Err(_) => Err(TuiError::Message(
                "the headless client timed out waiting for its frame".into(),
            )),
        }
    }
}

/// Attaches a headless fullscreen client of `width` by `height` cells to
/// `session` on the daemon at `paths`, through the client's own network
/// worker, as `quip resume <ID>` does. Returns once `hooks` accepts a frame;
/// the worker keeps polling, and [`HeadlessChat::wait`] and
/// [`HeadlessChat::settle`] apply what it sends next. `limit` bounds the
/// wait for the frame.
pub async fn attach_headless(
    paths: RuntimePaths,
    session: SessionId,
    width: u16,
    height: u16,
    hooks: &mut dyn Hooks,
    limit: Duration,
) -> Result<(HeadlessChat, Marks), TuiError> {
    open_headless(
        paths,
        LaunchMode::Resume {
            session: Some(session),
            initial_prompt: None,
        },
        width,
        height,
        hooks,
        limit,
    )
    .await
}

/// Opens a headless fullscreen client as [`attach_headless`] does, for any
/// launch: `LaunchMode::Resume { session: None, .. }` opens the standalone
/// picker, which draws inline until a chat attaches.
pub async fn open_headless(
    paths: RuntimePaths,
    mode: LaunchMode,
    width: u16,
    height: u16,
    hooks: &mut dyn Hooks,
    limit: Duration,
) -> Result<(HeadlessChat, Marks), TuiError> {
    // As `app::run`: the display profile, on a connection of its own.
    let mut client = tokio::time::timeout(Duration::from_secs(2), Client::connect(&paths))
        .await
        .map_err(|_| TuiError::Unreachable("daemon connection timed out".into()))??;
    let profile = match tokio::time::timeout(
        Duration::from_millis(250),
        client.request(ClientAction::GetDisplayProfile),
    )
    .await
    {
        Ok(Ok(ServerResult::DisplayProfile(profile))) => profile,
        _ => None,
    };
    drop(client);
    let standalone_picker = matches!(mode, LaunchMode::Resume { session: None, .. });
    let layout = if standalone_picker {
        TerminalMode::Regular
    } else {
        TerminalMode::Fullscreen
    };
    let mut chat = HeadlessChat::with_layout(width, height, layout);
    chat.chat_layout = TerminalMode::Fullscreen;
    chat.app.ephemeral = matches!(
        mode,
        LaunchMode::New {
            ephemeral: true,
            ..
        }
    );
    chat.app.profile = profile;
    // As `app::run`: the capacity banner's dismissals live in the state
    // directory.
    chat.app.probe = super::probe::Probe::new(Some(&paths.state));
    chat.app.paths = Some(paths.clone());
    if standalone_picker {
        chat.app.screen = Screen::Picker;
        chat.app.picker_all = true;
    }
    // The client's first frame, before anything arrives.
    chat.draw();
    let (actions, action_rx) = mpsc::channel(16);
    let (updates, update_rx) = mpsc::channel(8);
    chat.actions = actions;
    chat.unhandled = None;
    chat.updates = Some(update_rx);
    hooks.before_worker();
    chat.worker = Some(tokio::spawn(network::work(
        paths,
        mode.into(),
        action_rx,
        updates,
    )));
    let marks = chat.wait(hooks, limit).await?;
    Ok((chat, marks))
}

fn lines_text(lines: &[Line<'_>]) -> String {
    let mut text = String::new();
    for (index, line) in lines.iter().enumerate() {
        if index > 0 {
            text.push('\n');
        }
        for span in &line.spans {
            text.push_str(&span.content);
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_types::{
        BranchId, Message, NodeId, NodePayload, Role, RunLease, RunState, SessionTreeEntry,
        TreeEntryKind, TurnPhase,
    };

    fn session(name: &str) -> (Session, Branch) {
        let id = SessionId::new();
        let branch = BranchId::new();
        (
            Session {
                id,
                root_id: id,
                parent_id: None,
                copied_from: None,
                cwd: "/headless project".into(),
                name: name.into(),
                environment: None,
                binding: None,
                active_branch: branch,
                metadata_revision: 1,
                created_at: 1,
                updated_at: 2,
                archived: false,
            },
            Branch {
                id: branch,
                session_id: id,
                head: None,
                context_revision: 1,
            },
        )
    }

    fn nodes(branch: &Branch, turns: usize, last: &str) -> Vec<ConversationNode> {
        let mut parent = None;
        (0..turns * 2)
            .map(|index| {
                let (role, text) = if index % 2 == 0 {
                    (Role::User, format!("Question {index} about the parser"))
                } else if index + 1 == turns * 2 {
                    (Role::Assistant, format!("The final answer. {last}"))
                } else {
                    (Role::Assistant, format!("Answer {index}, in two words."))
                };
                let node = ConversationNode {
                    step_ms: None,
                    id: NodeId::new(),
                    session_id: branch.session_id,
                    branch_id: branch.id,
                    parent,
                    payload: NodePayload::Message(Message::text(role, &text)),
                    created_at: 1,
                };
                parent = Some(node.id);
                node
            })
            .collect()
    }

    fn attached(width: u16, height: u16, marker: &str) -> (HeadlessChat, Branch) {
        let mut chat = HeadlessChat::new(width, height);
        let (session, branch) = session("Headless");
        chat.attach(
            session,
            branch.clone(),
            nodes(&branch, 30, marker),
            Vec::new(),
        );
        chat.draw();
        (chat, branch)
    }

    #[test]
    fn a_headless_chat_draws_its_newest_answer_and_redraws_after_a_resize() {
        let (mut chat, branch) = attached(120, 40, "MARKER-ONE");
        assert_eq!(chat.size(), (120, 40));
        assert!(chat.screen_contains("MARKER-ONE"), "{}", chat.screen());
        assert_eq!(chat.frames(), 1);
        chat.resize(80, 30);
        chat.draw();
        assert_eq!(chat.size(), (80, 30));
        assert_eq!(chat.screen().lines().count(), 30);
        assert!(chat.screen_contains("MARKER-ONE"));

        // A commit replaces the window; the new answer is drawn.
        chat.history(branch.clone(), nodes(&branch, 31, "MARKER-TWO"), Vec::new());
        chat.draw();
        assert!(chat.screen_contains("MARKER-TWO"), "{}", chat.screen());

        // Typing reaches the editor.
        chat.type_text("hello there");
        chat.draw();
        assert!(chat.screen_contains("hello there"));
        assert!(!chat.key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE)));
        assert!(!chat.backspace());
        chat.draw();
        assert!(chat.screen_contains("hello the") && !chat.screen_contains("hello ther"));
    }

    #[test]
    fn marks_count_the_history_nodes_an_update_delivers() {
        let (session, branch) = session("Counted");
        let attached = nodes(&branch, 5, "END");
        let bytes: u64 = attached
            .iter()
            .map(|node| serde_json::to_vec(node).unwrap().len() as u64)
            .sum();
        let mut marks = Marks::default();
        marks.count(&Update::Attached {
            ephemeral: false,
            session: Box::new(session),
            branch: branch.clone(),
            nodes: attached.clone(),
            run: None,
            summaries: Vec::new(),
            names: AgentNames::new(),
        });
        assert_eq!((marks.nodes, marks.node_bytes), (10, bytes));
        marks.count(&Update::History {
            branch,
            nodes: attached[..4].to_vec(),
            older: true,
            summaries: Vec::new(),
            names: AgentNames::new(),
        });
        marks.count(&Update::Run(None));
        assert_eq!(marks.nodes, 14);
        assert!(marks.node_bytes > bytes);
    }

    #[test]
    fn previews_of_an_active_turn_are_drawn() {
        let (mut chat, branch) = attached(100, 30, "END");
        let run = Run {
            id: quip_types::RunId::new(),
            session_id: branch.session_id,
            branch_id: branch.id,
            epoch: 1,
            state: RunState::Running,
            reason: None,
            pause_requested: false,
            pause_reason: None,
            final_response: None,
            attempt_started_at: None,
            model_retry: None,
        };
        chat.set_run(Some(run.clone()));
        chat.preview(TurnPreview {
            steerable: true,
            settled_tools: None,
            cache_apart: None,
            lease: RunLease {
                run_id: run.id,
                epoch: run.epoch,
            },
            stream_id: "stream".into(),
            revision: 1,
            phase: TurnPhase::Generating,
            text: "Streaming STREAMED-WORDS now".into(),
            thinking: String::new(),
            tools: Vec::new(),
            usage: Default::default(),
            truncated: false,
            notices: Vec::new(),
            text_offset: 0,
            thinking_offset: 0,
            settings_keys: None,
            summarized_bytes: None,
            prefill: None,
            wait: None,
        });
        chat.draw();
        assert!(chat.screen_contains("STREAMED-WORDS"), "{}", chat.screen());
    }

    #[test]
    fn regular_mode_draws_the_inline_document() {
        let mut chat = HeadlessChat::with_layout(90, 20, TerminalMode::Regular);
        let (session, branch) = session("Inline");
        chat.attach(
            session,
            branch.clone(),
            nodes(&branch, 4, "INLINE-END"),
            Vec::new(),
        );
        let (rows, changed) = chat.inline_document();
        assert!(rows > 0 && changed);
        chat.draw();
        assert!(chat.screen_contains("INLINE-END"), "{}", chat.screen());
        assert!(!chat.inline_document().1);
    }

    #[test]
    fn the_picker_filters_its_rows_by_the_query() {
        let mut chat = HeadlessChat::new(100, 30);
        let entries = (0..50)
            .map(|index| {
                let (mut session, _) = session(&format!("chat {index}"));
                session.updated_at = index;
                PickerEntry {
                    session,
                    first_prompt: Some(if index % 5 == 0 {
                        "fix the lexer".into()
                    } else {
                        "write docs".into()
                    }),
                    message_count: 3,
                }
            })
            .collect();
        chat.show_picker(entries);
        assert!(chat.picker_shown());
        assert_eq!(chat.picker_matches(), 50);
        chat.set_draft("lexer").unwrap();
        assert_eq!(chat.picker_matches(), 10);
        chat.draw();
    }

    #[test]
    fn the_tree_opens_on_a_page_and_filters_as_its_query_is_typed() {
        let (mut chat, branch) = attached(100, 30, "TREE");
        let (session, _) = session("Tree");
        let session = Session {
            id: branch.session_id,
            active_branch: branch.id,
            ..session
        };
        let mut parent = None;
        let entries: Vec<_> = (0..200)
            .map(|index| {
                let id = NodeId::new();
                let entry = SessionTreeEntry {
                    id,
                    parent,
                    kind: if index % 2 == 0 {
                        TreeEntryKind::User
                    } else {
                        TreeEntryKind::Assistant
                    },
                    preview: format!("entry {index} about {}", ["opal", "jade"][index % 2]),
                    on_active_path: true,
                    label: None,
                    label_timestamp: None,
                };
                parent = Some(id);
                entry
            })
            .rev()
            .collect();
        let head = entries.first().map(|entry| entry.id);
        chat.open_tree(SessionTreePage {
            session,
            branch: Branch { head, ..branch },
            entries,
            next: None,
        });
        assert!(chat.tree_shown());
        chat.type_text("opal");
        chat.draw();
        assert!(chat.screen_contains("opal"), "{}", chat.screen());
    }

    #[test]
    fn transcript_search_indexes_rows_once_and_matches_each_query() {
        let (mut chat, _) = attached(80, 30, "needle");
        let rows = chat.transcript_rows(80);
        assert!(!rows.is_empty());
        assert!(rows.text().contains("needle"));
        // A new query reveals its first match, which scrolls a view that was
        // following the end; the same rows and query again change nothing.
        let mut search = TranscriptSearch::new("question 1");
        assert!(search.refresh(&rows));
        assert!(!search.refresh(&rows));
        search.push('5');
        search.refresh(&rows);
        search.pop();
        search.refresh(&rows);
        assert!(!search.refresh(&rows));
    }
}
