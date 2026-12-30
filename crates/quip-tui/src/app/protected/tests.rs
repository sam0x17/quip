use super::*;
use crate::{keymap::Keymap, terminal::input::pair};
use ratatui::{Terminal, backend::TestBackend, style::Color};
use rustix::io::write;
use std::os::fd::OwnedFd;
use tokio::time::timeout;

const MARKER: &str = "synthetic-value";

mod foreground;

/// The paired runtime test supplies the exact local session and an empty
/// field bound to its review socket. Give it back with a single live atom.
pub(crate) async fn fixture_entry(
    root: SessionId,
    branch: BranchId,
    field: Field,
    inline: bool,
    terminal: (OwnedFd, OwnedFd),
) -> (Field, Box<Fixture>) {
    let mut t = attached_terminal(root, branch, terminal);
    t.app.protected.field = field;
    enter(&mut t, inline).await;
    (std::mem::take(&mut t.app.protected.field), t)
}

fn attached_terminal(
    root: SessionId,
    branch: BranchId,
    terminal: (OwnedFd, OwnedFd),
) -> Box<Fixture> {
    let mut app = super::super::tests::attached();
    let s = app.session.as_mut().unwrap();
    s.id = root;
    s.root_id = root;
    s.active_branch = branch;
    let b = app.branch.as_mut().unwrap();
    b.session_id = root;
    b.id = branch;
    Box::new(Fixture::with_terminal(app, terminal))
}

async fn enter(t: &mut Fixture, inline: bool) {
    if inline {
        t.feed(b"\x1b[200~secret`synthetic-value`\x1b[201~", 1)
            .await;
        assert!(t.draw(48, false).contains("Reading paste"));
        t.step().await;
    } else {
        t.type_text("/secret synthetic-value").await;
        assert!(t.draw(80, true).contains("/secret ******"));
        t.feed(b"\r", 1).await;
    }
    let label = t.app.editor.text();
    assert!(label.starts_with("{{SECRET_ID=") && !label.contains(MARKER));
    assert_eq!(t.app.protected.spans(), vec![0..label.len()]);
    t.draw(80, true);
    assert!(t.app.protected.feedback().is_none() && !t.source.input.ready().unwrap());
}

pub(crate) struct Fixture {
    app: App,
    writer: OwnedFd,
    tty: OwnedFd,
    source: Source,
    schedule: Schedule,
    actions: mpsc::Sender<Action>,
    received: mpsc::Receiver<Action>,
}

impl Fixture {
    pub(crate) fn editor(&self) -> &crate::editor::Editor {
        &self.app.editor
    }

    fn new(app: App) -> Self {
        Self::with_terminal(app, pair().unwrap())
    }

    fn with_terminal(mut app: App, (writer, tty): (OwnedFd, OwnedFd)) -> Self {
        let mut source = Source::new(&tty, &mut app).unwrap();
        source.capture_fixture();
        source.fixture_focus(&mut app);
        let (actions, received) = mpsc::channel(16);
        Self {
            app,
            writer,
            tty,
            source,
            schedule: Schedule::default(),
            actions,
            received,
        }
    }

    fn write(&self, raw: &[u8]) {
        assert_eq!(write(&self.writer, raw).unwrap(), raw.len());
    }

    async fn step(&mut self) -> bool {
        self.source.bind(&mut self.app, false);
        let reading = timeout(Duration::from_secs(2), self.source.next(&self.app))
            .await
            .unwrap()
            .unwrap();
        let (quit, dirty) =
            self.source
                .dispatch(&mut self.app, reading, &self.actions, &mut self.schedule);
        assert!(!quit);
        assert!(!format!("{:?}", self.app.editor).contains(MARKER));
        assert!(self.received.try_recv().is_err());
        dirty
    }

    async fn feed(&mut self, raw: &[u8], deliveries: usize) {
        self.write(raw);
        for _ in 0..deliveries {
            self.step().await;
        }
    }

    async fn type_text(&mut self, text: &str) {
        self.feed(text.as_bytes(), text.chars().count()).await;
    }

    fn draw(&mut self, width: u16, fullscreen: bool) -> String {
        self.app.fullscreen = fullscreen;
        self.source.bind(&mut self.app, false);
        let red = self.app.protected.reserved();
        let output = if fullscreen {
            let mut terminal = Terminal::new(TestBackend::new(width, 16)).unwrap();
            let frame = terminal.draw(|f| self.app.draw(f)).unwrap();
            if red {
                assert!(
                    frame
                        .buffer
                        .content
                        .iter()
                        .any(|cell| cell.fg == Color::Red)
                );
            }
            frame
                .buffer
                .content
                .iter()
                .map(|cell| cell.symbol())
                .collect::<String>()
        } else {
            let lines = self.app.composed_lines(width, 16);
            if red {
                assert!(lines.iter().any(|l| {
                    l.spans
                        .iter()
                        .any(|s| l.style.patch(s.style).fg == Some(Color::Red))
                }));
            }
            lines
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n")
        };
        assert!(!output.contains(MARKER));
        self.schedule.drew(Instant::now());
        self.source.displayed(&mut self.app, width, 16).unwrap();
        output
    }
}

#[tokio::test]
async fn command_mask_is_constant_and_submit_and_upgrade_are_reserved() {
    for fullscreen in [false, true] {
        for width in [32, 100] {
            let mut t = Fixture::new(super::super::tests::attached());
            t.type_text("/secret ").await;
            let empty = t.draw(width, fullscreen);
            assert!(empty.contains("/secret ******"));
            t.write(MARKER.as_bytes());
            for _ in MARKER.chars() {
                assert!(!t.step().await);
            }
            assert_eq!(t.app.editor.text(), "/secret");
            let filled = t.draw(width, fullscreen);
            assert_eq!(
                filled.lines().find(|s| s.contains("******")),
                empty.lines().find(|s| s.contains("******"))
            );
            assert!(t.app.handoff(&mut None).is_none());
            t.feed(b"\r", 1).await;
            assert_eq!(t.app.protected.spans(), vec![0..t.app.editor.text().len()]);
            assert!(t.app.protected.feedback().is_none());
            assert!(t.draw(width, fullscreen).contains("Sealed  /secret ******"));
            t.feed(b"\r", 1).await;
            assert!(t.app.protected.field.live());
            assert!(t.app.handoff(&mut None).is_none());
        }
    }
}

#[tokio::test]
async fn sealed_paste_shows_syntax_without_mutating_wrapped_labels_or_selection() {
    for fullscreen in [false, true] {
        let mut t = Fixture::new(super::super::tests::attached());
        t.feed(
            b"\x1b[200~secret`synthetic-value`secret```\nsynthetic-value\n```\x1b[201~",
            2,
        )
        .await;
        let labels = t.app.editor.text().to_owned();
        let ranges = t.app.protected.spans();
        assert_eq!(ranges.len(), 2);
        assert!(
            t.draw(100, fullscreen)
                .contains("Sealed  secret`******`  secret```******```")
        );
        assert!(t.draw(32, fullscreen).contains("2/2 secret```******```"));
        t.app.editor.select(ranges[0].start, ranges[0].end);
        assert!(t.draw(32, fullscreen).contains("1/2 secret`******`"));
        assert_eq!(t.app.editor.selection(), Some(ranges[0].clone()));
        assert_eq!(t.app.editor.text(), labels);
        t.app.protected.field.invalidate();
        assert!(!t.draw(100, fullscreen).contains("******"));
        assert_eq!(t.app.editor.text(), labels);
    }
}

#[tokio::test]
async fn draft_highlighting_tracks_bindings_across_expiry_copy_and_undo() {
    fn highlighted(app: &mut App, label: &str) -> bool {
        let lines = app.composed_lines(100, 16);
        let draft = lines
            .iter()
            .find(|line| line.to_string().contains(label))
            .expect("the label stays visible");
        draft
            .spans
            .iter()
            .any(|span| span.content == label && span.style.fg == Some(Color::Red))
    }

    for case in 0..3 {
        let mut t = Fixture::new(super::super::tests::attached());
        enter(&mut t, true).await;
        let label = t.app.editor.text().to_owned();
        assert!(highlighted(&mut t.app, &label));
        match case {
            0 => {
                let expiry = t.app.protected.field.next_expiry().unwrap();
                t.app.protected.field.expire(expiry);
            }
            1 => t.app.editor = t.app.editor.clone(),
            _ => {
                t.app.editor.insert("!").unwrap();
                t.app.editor.undo();
            }
        }
        assert!(!highlighted(&mut t.app, &label));
    }
}

#[tokio::test]
async fn mixed_paste_is_atomic_and_remapped_typeahead_stays_text() {
    let mut app = super::super::tests::attached();
    app.set_keymap(Keymap::test_bindings(&[(KeyAction::TuiInputSubmit, "z")]));
    let mut t = Fixture::new(app);
    t.feed(
        b"\x1b[200~before secret`synthetic-value` and secret```a\nb``` end\x1b[201~z\r",
        4,
    )
    .await;
    let spans = t.app.protected.spans();
    assert_eq!(spans.len(), 2);
    let text = t.app.editor.text();
    assert_eq!(&text[..spans[0].start], "before ");
    assert_eq!(&text[spans[0].end..spans[1].start], " and ");
    assert_eq!(&text[spans[1].end..], " endz");
    assert!(t.app.protected.feedback().is_none());
    t.draw(80, true);
    t.feed(&b"\x1b[D".repeat(6), 6).await;
    assert_eq!(t.app.editor.cursor(), spans[1].start);
    t.feed(b"\x1b[3~", 1).await;
    assert_eq!(t.app.protected.spans(), spans[..1]);
    t.feed(&b"\x1b[D".repeat(5), 5).await;
    t.feed(b"\x7f", 1).await;
    assert!(!t.app.protected.reserved());
    assert_eq!(t.app.editor.text(), "before  and  endz");
    t.app.editor.undo();
    t.source.bind(&mut t.app, false);
    assert!(!t.app.protected.reserved());
}

#[tokio::test]
async fn buffered_shortcuts_cannot_move_to_an_independently_selected_label() {
    let mut t = Fixture::new(super::super::tests::attached());
    t.type_text("secret`synthetic-value` end").await;
    t.draw(80, true);
    let span = t.app.protected.spans().pop().unwrap();
    t.write(b"\x1b[D\r");
    timeout(Duration::from_secs(2), async {
        while !t.source.input.ready().unwrap() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    t.app.editor.select(span.end, span.end);
    t.step().await;
    assert_eq!(t.app.protected.feedback(), Some(Feedback::Blocked));
    assert_eq!(t.app.editor.cursor(), span.end);
}

#[tokio::test]
async fn focus_loss_preserves_draft_and_recovery_requires_a_visible_fresh_press() {
    let mut t = Fixture::new(super::super::tests::attached());
    t.type_text("draft secret`synthetic-value").await;
    assert!(t.draw(80, true).contains("secret`******`"));
    t.feed(b"\x1b[O", 1).await;
    assert!(t.app.terminal_unfocused);
    assert_eq!(t.app.protected.feedback(), Some(Feedback::Blocked));
    t.feed(b"discarded\x07", 1).await;
    t.feed(b"\x1b[I", 1).await;
    assert!(!t.app.terminal_unfocused);
    t.feed(b"\x07", 1).await;
    assert!(t.draw(80, false).contains("Ctrl+G"));
    t.feed(b"\x1b[103;5u", 1).await;
    assert!(!t.app.protected.reserved());
    assert_eq!(t.app.editor.text(), "draft secret");
    t.type_text(" ok").await;
    assert_eq!(t.app.editor.text(), "draft secret ok");
}

#[tokio::test]
async fn unsupported_sessions_do_not_pass_a_literal_to_the_editor() {
    for case in 0..5 {
        let mut app = super::super::tests::attached();
        match case {
            0 => app.ephemeral = true,
            1 => app.session.as_mut().unwrap().archived = true,
            2 => app.session.as_mut().unwrap().parent_id = Some(SessionId::new()),
            3 => app.upgrade_required = true,
            _ => {
                let mut paths =
                    quip_runtime::RuntimePaths::new("/test/state", "/test/config").unwrap();
                paths.remote = true;
                app.paths = Some(paths);
            }
        }
        let mut t = Fixture::new(app);
        t.feed(b"\x1b[200~secret`synthetic-value`\x1b[201~", 2)
            .await;
        assert_eq!(t.app.protected.feedback(), Some(Feedback::Blocked));
        assert!(t.app.editor.is_empty());
        assert!(t.draw(60, true).contains("discarded"));
    }
}

#[tokio::test]
async fn typed_fence_expires_and_same_text_replacement_cannot_revive_a_slot() {
    for case in 0..4 {
        let mut t = Fixture::new(super::super::tests::attached());
        t.type_text("secret```synthetic-value").await;
        assert!(t.draw(80, true).contains("secret```******```"));
        t.type_text("\rsecond```").await;
        assert_eq!(t.app.protected.spans().len(), 1);
        let text = t.app.editor.text().to_owned();
        let expiry = t
            .source
            .deadline(&t.app, &mut t.schedule, false, false)
            .unwrap()
            .unwrap();
        assert!(expiry > Instant::now());
        match case {
            0 => t.app.editor.set_text(&text).unwrap(),
            1 => t.app.session.as_mut().unwrap().archived = true,
            2 => assert!(t.source.refresh(&mut t.app, expiry)),
            _ => t
                .app
                .set_keymap(Keymap::test_bindings(&[(KeyAction::TuiInputSubmit, "z")])),
        }
        t.source.bind(&mut t.app, false);
        assert!(t.app.protected.spans().is_empty());
        assert_eq!(t.app.editor.text(), text);
    }
}

#[tokio::test]
async fn capture_times_out_and_a_delayed_edit_cannot_move_to_another_draft() {
    for stale in [false, true] {
        let mut t = Fixture::new(super::super::tests::attached());
        t.type_text("/secret synthetic-value").await;
        let end = t
            .source
            .deadline(&t.app, &mut t.schedule, false, false)
            .unwrap()
            .unwrap();
        if stale {
            t.write(b"\r");
            let reading = t.source.next(&t.app).await.unwrap();
            t.app.editor.set_text("different draft").unwrap();
            t.source
                .dispatch(&mut t.app, reading, &t.actions, &mut t.schedule);
            assert_eq!(t.app.editor.text(), "different draft");
        } else {
            assert!(t.source.refresh(&mut t.app, end));
        }
        assert_eq!(t.app.protected.feedback(), Some(Feedback::Blocked));
        assert!(!t.app.protected.field.live());
        assert!(t.draw(70, false).contains("Ctrl+G"));
    }
}

#[tokio::test]
async fn prefilled_markers_are_recognized_even_when_use_is_unavailable() {
    for (prefix, suffix) in [
        ("/secret", " synthetic-value"),
        ("secret", "`synthetic-value`"),
    ] {
        for paste in [false, true] {
            let mut app = super::super::tests::attached();
            app.session.as_mut().unwrap().archived = true;
            app.editor.set_text(prefix).unwrap();
            let mut t = Fixture::new(app);
            if paste {
                t.feed(format!("\x1b[200~{suffix}\x1b[201~").as_bytes(), 2)
                    .await;
            } else {
                t.feed(suffix.as_bytes(), 1).await;
            }
            assert_eq!(t.app.protected.feedback(), Some(Feedback::Blocked));
            assert_eq!(t.app.editor.text(), prefix);
            assert!(!t.app.protected.field.live());
        }
    }
}

#[tokio::test]
async fn fresh_draw_after_discarded_input_rearms_recovery_only_when_visible() {
    let mut t = Fixture::new(super::super::tests::attached());
    t.type_text("/secret synthetic-value").await;
    t.feed(b"\x03", 1).await;
    assert!(t.draw(50, false).contains("Ctrl+G"));
    t.write(b"x");
    assert!(
        t.step().await,
        "discard consumed the dismissal key and needs a fresh draw"
    );
    for (width, height) in [(0, 16), (1, 16), (60, 1)] {
        t.source.displayed(&mut t.app, width, height).unwrap();
        t.write(b"\x07");
        assert!(t.step().await);
        assert_eq!(t.app.protected.feedback(), Some(Feedback::Blocked));
    }
    assert!(t.draw(50, false).contains("Ctrl+G"));
    t.feed(b"\x07", 1).await;
    assert!(!t.app.protected.reserved());
    assert_eq!(t.app.editor.text(), "/secret");
}

#[tokio::test]
async fn completed_read_cannot_cross_a_rebind_or_a_different_reader() {
    let mut t = Fixture::new(super::super::tests::attached());
    t.feed(b"\x1b[200~secret`synthetic-value`\x1b[201~", 1)
        .await;
    let receipt = t.source.next(&t.app).await.unwrap();
    assert!(t.source.pending.is_some());
    let other = super::super::tests::attached();
    t.app.session = other.session;
    t.app.branch = other.branch;
    assert!(t.source.bind(&mut t.app, false));
    assert!(t.source.pending.is_none());
    t.source
        .dispatch(&mut t.app, receipt, &t.actions, &mut t.schedule);
    assert_eq!(t.app.protected.feedback(), Some(Feedback::Blocked));
    assert!(t.app.editor.is_empty() && !t.app.protected.field.live());

    let mut a = Fixture::new(super::super::tests::attached());
    let mut b = Fixture::new(super::super::tests::attached());
    a.write(b"x");
    b.write(b"y");
    let receipt = a.source.next(&a.app).await.unwrap();
    let _b = b.source.next(&b.app).await.unwrap();
    b.source
        .dispatch(&mut b.app, receipt, &b.actions, &mut b.schedule);
    assert!(b.app.editor.is_empty());
    assert_eq!(b.app.protected.feedback(), Some(Feedback::Blocked));
}

#[tokio::test]
async fn unavailable_modal_uses_its_own_prefill_and_accepts_ordinary_paste() {
    for rename in [false, true] {
        let mut app = super::super::tests::attached();
        app.editor.set_text("unchanged").unwrap();
        if rename {
            let mut editor = crate::editor::Editor::new();
            editor.set_text("/secret").unwrap();
            app.rename_dialog = Some(editor);
        } else {
            let mut search = crate::app::search::Search::new(&app.keymap);
            search.paste("/secret");
            app.search = Some(search);
        }
        let mut t = Fixture::new(app);
        t.feed(b"\x1b[200~ synthetic-value\x1b[201~", 2).await;
        assert_eq!(t.app.protected.feedback(), Some(Feedback::Blocked));
        assert_eq!(t.app.recipient().0.text(), "/secret");
        assert_eq!(t.app.editor.text(), "unchanged");
        assert!(t.draw(80, true).contains("Ctrl+G"));
        t.feed(b"\x07", 1).await;
        t.feed(b"\x1b[200~s/folder/\x1b[201~", 2).await;
        assert_eq!(t.app.recipient().0.text(), "/secrets/folder/");
        assert_eq!(t.app.editor.text(), "unchanged");
        assert!(!t.app.protected.reserved());
    }
}

impl Fixture {
    pub(crate) async fn answer(
        &mut self,
        review: crate::terminal::input::Review,
        decline: bool,
        paused: Option<tokio::sync::oneshot::Sender<()>>,
    ) -> Result<crate::terminal::input::Consent, crate::terminal::input::Rejected> {
        use crate::terminal::input::ReviewView;
        let challenge = review.challenge_for_fixture().to_owned();
        let view = ReviewView {
            width: 100,
            height: 20,
            changed: Default::default(),
        };
        let mut approval = self
            .source
            .approve(&mut self.app, &self.tty, review, view)
            .await
            .unwrap();
        let seen = rendered(&self.writer).await;
        assert!(seen.contains(&challenge) && seen.contains("fixture/checks"));
        assert!(!seen.contains(MARKER));
        let mut signal = paused;
        if decline {
            write(&self.writer, b"\x1b[27u").unwrap();
            assert!(approval.advance().await.is_err());
            return Err(crate::terminal::input::Rejected);
        }
        for code in challenge.bytes().chain([13]) {
            // Harmless timers may win before a key and mid-sequence.
            assert!(
                timeout(Duration::from_millis(2), approval.advance())
                    .await
                    .is_err()
            );
            let prefix = format!("\x1b[{code}");
            assert_eq!(
                write(&self.writer, prefix.as_bytes()).unwrap(),
                prefix.len()
            );
            assert!(
                timeout(Duration::from_millis(2), approval.advance())
                    .await
                    .is_err()
            );
            assert_eq!(write(&self.writer, b"u").unwrap(), 1);
            let step = timeout(Duration::from_secs(2), approval.advance())
                .await
                .unwrap()?;
            if code == 13 {
                return Ok(step.unwrap());
            }
            assert!(step.is_none());
            if let Some(started) = signal.take() {
                started.send(()).unwrap();
                // No further keystroke. Withdrawal must end the prompt.
                let _ = approval.advance().await;
                panic!("unexpected terminal input after pause");
            }
        }
        unreachable!()
    }

    pub(crate) async fn recover(&mut self) {
        assert_eq!(self.source.input.feedback(), Some(Feedback::Blocked));
        assert!(self.app.protected.review().is_none());
        assert!(self.draw(80, true).contains("Ctrl+G"));
        self.feed(b"\x07", 1).await;
        assert!(!self.app.protected.reserved());
        self.type_text(" ok").await;
        assert!(self.app.editor.text().ends_with(" ok"));
    }
}

async fn rendered(master: &OwnedFd) -> String {
    use rustix::{
        fs::{OFlags, fcntl_getfl, fcntl_setfl},
        io::{Errno, read},
    };
    let flags = fcntl_getfl(master).unwrap();
    fcntl_setfl(master, flags | OFlags::NONBLOCK).unwrap();
    let mut bytes = Vec::new();
    let mut scratch = [0; 1024];
    timeout(Duration::from_secs(2), async {
        loop {
            match read(master, &mut scratch) {
                Ok(0) => panic!("terminal closed"),
                Ok(n) => bytes.extend_from_slice(&scratch[..n]),
                Err(Errno::AGAIN) if !bytes.is_empty() => break,
                Err(Errno::AGAIN) => tokio::task::yield_now().await,
                Err(err) => panic!("could not observe test terminal {err}"),
            }
        }
    })
    .await
    .unwrap();
    fcntl_setfl(master, flags).unwrap();
    String::from_utf8(bytes).unwrap()
}

#[test]
fn review_requires_an_entire_focused_screen_without_any_chat_content() {
    let mut app = super::super::tests::attached();
    app.editor.set_text("ordinary-draft").unwrap();
    app.protected.review = Some(vec![
        "Review a single use".into(),
        "Challenge 39ae80".into(),
    ]);
    app.fullscreen = true;
    assert!(!app.approval_visible(100, 20));
    app.protected.focused = true;
    for (width, height, fullscreen, lost, complete) in [
        (20, 2, true, false, true),
        (19, 2, true, false, false),
        (100, 1, true, false, false),
        (100, 20, false, false, false),
        (100, 20, true, true, false),
    ] {
        app.fullscreen = fullscreen;
        app.terminal_unfocused = lost;
        assert_eq!(app.approval_visible(width, height), complete);
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        let frame = terminal.draw(|f| app.draw(f)).unwrap();
        let output = frame
            .buffer
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(!output.contains("ordinary-draft"));
        assert_eq!(output.contains("39ae80"), complete);
        assert_eq!(output.contains("Review a single use"), complete);
        assert!(app.composed_lines(width, height).is_empty());
        assert!(app.inline_document(width, height).is_empty());
        assert!(app.handoff(&mut None).is_none());
    }
}

#[tokio::test]
async fn a_public_refusal_voids_a_pending_raw_edit_and_leaves_recovery_with_the_reader() {
    let mut t = Fixture::new(super::super::tests::attached());
    t.type_text("kept ").await;
    t.source.bind(&mut t.app, false);
    t.write(b"x");
    let receipt = timeout(Duration::from_secs(2), t.source.next(&t.app))
        .await
        .unwrap()
        .unwrap();
    t.app.discard_public_input();
    assert_eq!(
        t.source
            .dispatch(&mut t.app, receipt, &t.actions, &mut t.schedule),
        (false, true)
    );
    assert_eq!(t.app.editor.text(), "kept ");
    t.recover().await;
    assert_eq!(t.app.editor.text(), "kept  ok");
}
