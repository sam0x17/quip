//! The terminal client's frames in the performance trace (performance design
//! 4.11 and budget B2f).
//!
//! B2f runs from the receipt of an event to its frame on the terminal, so the
//! run loop notes each event as it receives it, before handling it
//! ([`Frames::receive`]), and passes whether a frame was already due. When
//! the loop next notes an event or starts a frame, an event whose handling
//! made a frame due, when none was before, names the frame, and its receipt
//! starts the frame's latency; so the earliest such event since the last
//! frame names it. A frame drawn only because work is under way, with no
//! event behind it, is a `tick`. The run loop adds one line per event
//! source, ahead of the code that handles it, and draws through
//! [`Frames::draw_fullscreen`] and [`Frames::draw_inline`]. Without a trace
//! the client skips timing and draws the same frame.

use super::App;
use crate::{TuiError, links::RowLinks, terminal::RowImage, transcript::Transcript};
use crossterm::event::Event;
use quip_runtime::perf_trace::{self, Record, Trace};
use ratatui::{
    Terminal,
    backend::{Backend, CrosstermBackend},
    layout::Size,
    text::Line,
};
use std::{
    io::{self, Write},
    time::Instant,
};

/// What made a frame due.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Cause {
    Key,
    Mouse,
    Paste,
    /// A new terminal size, the first frame, and the frame after the
    /// terminal is taken back from a suspended job or an external editor,
    /// or a layout switch: each paints the whole screen.
    Resize,
    /// The network worker's updates, and completions that arrive later.
    Update,
    /// Work under way, and timers such as the close hint's.
    Tick,
    Palette,
    Logo,
    Flash,
    /// A settings save's outcome, agent permissions another terminal saved,
    /// and a custom theme's file read again after it changed.
    Settings,
}

impl Cause {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Cause::Key => "key",
            Cause::Mouse => "mouse",
            Cause::Paste => "paste",
            Cause::Resize => "resize",
            Cause::Update => "update",
            Cause::Tick => "tick",
            Cause::Palette => "palette",
            Cause::Logo => "logo",
            Cause::Flash => "flash",
            Cause::Settings => "settings",
        }
    }

    /// The cause of a frame a terminal event makes due.
    pub(super) fn of(event: &Event) -> Self {
        match event {
            Event::Key(_) | Event::FocusGained | Event::FocusLost => Cause::Key,
            Event::Mouse(_) => Cause::Mouse,
            Event::Paste(_) => Cause::Paste,
            Event::Resize(..) => Cause::Resize,
        }
    }
}

/// The event the loop received last, while it is handled.
#[derive(Clone, Copy, Debug)]
struct Received {
    cause: Cause,
    at: Instant,
    /// Whether a frame was due before it.
    dirty: bool,
}

/// The run loop's frame records.
pub(super) struct Frames {
    trace: Option<&'static Trace>,
    /// The cause that made the next frame due, and when its event arrived.
    due: Option<(Cause, Instant)>,
    /// The event being handled.
    received: Option<Received>,
    /// The transcript's count of row cache rebuilds after the last frame.
    renders: u64,
}

impl Frames {
    /// The loop's frames; the first, which paints the whole screen, is due
    /// as a `resize` from now.
    pub(super) fn new(trace: Option<&'static Trace>) -> Self {
        Self {
            trace,
            due: trace.map(|_| (Cause::Resize, Instant::now())),
            received: None,
            renders: 0,
        }
    }

    /// Notes an event of `cause` that the loop received and is about to
    /// handle; `dirty` is whether a frame is due already.
    pub(super) fn receive(&mut self, cause: Cause, dirty: bool) {
        if self.trace.is_none() {
            return;
        }
        self.settle(dirty);
        self.received = Some(Received {
            cause,
            at: Instant::now(),
            dirty,
        });
    }

    /// The terminal was taken back from a suspended job or an external
    /// editor, or switched layout: the next frame paints the whole screen,
    /// as a `resize` received now, whatever was due before.
    pub(super) fn resumed(&mut self) {
        if self.trace.is_some() {
            self.received = None;
            self.due = Some((Cause::Resize, Instant::now()));
        }
    }

    /// Makes the event received last the frame's cause if handling it made
    /// the frame due; `dirty` is whether a frame is due now.
    fn settle(&mut self, dirty: bool) {
        if let Some(received) = self.received.take()
            && dirty
            && !received.dirty
            && self.due.is_none()
        {
            self.due = Some((received.cause, received.at));
        }
    }

    /// Starts a frame; `dirty` is whether one was due.
    pub(super) fn begin(&mut self, dirty: bool) -> Frame {
        let Some(trace) = self.trace else {
            return Frame { timing: None };
        };
        self.settle(dirty);
        let started = Instant::now();
        let (cause, event_at) = self.due.take().unwrap_or((Cause::Tick, started));
        Frame {
            timing: Some(Timing {
                trace,
                cause,
                event_at,
                started,
                t_us: perf_trace::now_us(),
                built: None,
            }),
        }
    }

    /// Records `frame` once the terminal write has succeeded.
    pub(super) fn end(&mut self, frame: Frame, transcript: &Transcript, logo_visible: bool) {
        let Some(timing) = frame.timing else {
            return;
        };
        let now = Instant::now();
        let built = timing.built.unwrap_or(now);
        let renders = transcript.renders();
        let rerenders = renders.wrapping_sub(self.renders);
        self.renders = renders;
        timing.trace.record(Record::Frame(perf_trace::Frame {
            t_us: timing.t_us,
            cause: timing.cause.as_str().into(),
            event_us: perf_trace::micros(timing.started.saturating_duration_since(timing.event_at)),
            build_us: perf_trace::micros(built.saturating_duration_since(timing.started)),
            draw_us: perf_trace::micros(now.saturating_duration_since(built)),
            rows_total: transcript.cached_row_count() as u64,
            transcript_rerenders: rerenders,
            logo_visible,
        }));
    }

    /// Keep images and the closing flush in the same measured frame as
    /// the text. A partial update must not count as a completed frame.
    pub(super) fn draw_fullscreen<W: Write>(
        &mut self,
        terminal: &mut Terminal<CrosstermBackend<W>>,
        app: &mut App,
        dirty: bool,
    ) -> io::Result<()> {
        let mut frame = self.begin(dirty);
        crate::terminal::synchronized::draw(terminal, |terminal| {
            frame.draw(terminal, app)?;
            terminal
                .backend_mut()
                .write_all(app.take_image_commands().as_bytes())
        })?;
        self.end(frame, &app.transcript, app.animating_logo());
        Ok(())
    }

    /// Headless backends complete the frame with the text draw alone.
    #[cfg(any(test, feature = "bench"))]
    pub(super) fn draw<B: Backend>(
        &mut self,
        terminal: &mut Terminal<B>,
        app: &mut App,
        dirty: bool,
    ) -> Result<(), B::Error> {
        let mut frame = self.begin(dirty);
        frame.draw(terminal, app)?;
        self.end(frame, &app.transcript, app.animating_logo());
        Ok(())
    }

    /// Draws the regular-mode view of a terminal of `size` as one frame;
    /// `dirty` is whether one was due. `write` puts the document on the
    /// terminal and returns how many of its last rows are on the screen.
    pub(super) fn draw_inline(
        &mut self,
        app: &mut App,
        size: Size,
        dirty: bool,
        write: impl FnOnce(
            Vec<Line<'static>>,
            Vec<RowLinks>,
            Vec<Option<RowImage>>,
        ) -> Result<usize, TuiError>,
    ) -> Result<(), TuiError> {
        let mut frame = self.begin(dirty);
        let (document, links, images) = frame.build(|| app.inline_frame(size.width, size.height));
        let length = document.len();
        let on_screen = write(document, links, images)?;
        app.inline_drawn(size.width, length - on_screen);
        self.end(frame, &app.transcript, app.animating_logo());
        Ok(())
    }
}

/// A frame being drawn.
pub(super) struct Frame {
    timing: Option<Timing>,
}

struct Timing {
    trace: &'static Trace,
    cause: Cause,
    event_at: Instant,
    started: Instant,
    t_us: u64,
    built: Option<Instant>,
}

impl Frame {
    fn draw<B: Backend>(
        &mut self,
        terminal: &mut Terminal<B>,
        app: &mut App,
    ) -> Result<(), B::Error> {
        terminal.draw(|surface| self.build(|| app.draw(surface)))?;
        Ok(())
    }

    /// Builds the frame's content; what follows is writing it out.
    pub(super) fn build<T>(&mut self, build: impl FnOnce() -> T) -> T {
        let output = build();
        if let Some(timing) = &mut self.timing {
            timing.built = Some(Instant::now());
        }
        output
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_types::{ConversationNode, Message, NodeId, NodePayload, Role};
    use ratatui::backend::TestBackend;

    fn chat() -> App {
        let mut app = super::super::tests::attached();
        let session = app.session.clone().unwrap();
        let branch = app.branch.clone().unwrap();
        for index in 0..30 {
            app.transcript.append(&ConversationNode {
                step_ms: None,
                id: NodeId::new(),
                session_id: session.id,
                branch_id: branch.id,
                parent: None,
                payload: NodePayload::Message(Message::text(
                    if index % 2 == 0 {
                        Role::User
                    } else {
                        Role::Assistant
                    },
                    format!("message {index}: {}", "words to wrap ".repeat(index)),
                )),
                created_at: 1,
            });
        }
        app
    }

    fn cells(terminal: &Terminal<TestBackend>) -> ratatui::buffer::Buffer {
        terminal.backend().buffer().clone()
    }

    /// A trace, with its directory, which is removed when the test drops
    /// it. The frames take a `'static` trace, so the trace itself is leaked;
    /// [`recorded`] finishes it, which closes its file.
    fn traced() -> (&'static Trace, tempfile::TempDir) {
        let directory = tempfile::tempdir().unwrap();
        let trace = Box::leak(Box::new(Trace::open(directory.path(), "tui").unwrap()));
        (trace, directory)
    }

    /// The frames `trace` recorded, once it is finished.
    fn recorded(trace: &Trace) -> Vec<perf_trace::Frame> {
        trace.finish();
        perf_trace::read_file(trace.path())
            .unwrap()
            .into_iter()
            .filter_map(|record| match record.unwrap() {
                Record::Frame(frame) => Some(frame),
                _ => None,
            })
            .collect()
    }

    /// Microseconds a test's event handling takes.
    const HANDLING_US: u64 = 30_000;

    fn handle() {
        std::thread::sleep(std::time::Duration::from_micros(HANDLING_US));
    }

    enum Output {
        DelayFlush,
        FailFlush,
        FailImage,
    }

    struct Screen {
        output: Output,
        bytes: Vec<u8>,
        closed: bool,
    }

    const BEGIN: &str = "\x1b[?2026h";
    const END: &str = "\x1b[?2026l";
    const IMAGE: &str = "\x1b_Ga=t,";

    impl Write for Screen {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if matches!(self.output, Output::FailImage)
                && bytes.windows(IMAGE.len()).any(|w| w == IMAGE.as_bytes())
            {
                return Err(io::Error::other("image write"));
            }
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            if !self.closed && self.bytes.ends_with(END.as_bytes()) {
                self.closed = true;
                match self.output {
                    Output::DelayFlush => handle(),
                    Output::FailFlush => return Err(io::Error::other("closing flush")),
                    Output::FailImage => {}
                }
            }
            Ok(())
        }
    }

    fn fullscreen(output: Output) -> (io::Result<()>, Vec<perf_trace::Frame>) {
        use ratatui::{TerminalOptions, Viewport, layout::Rect};

        let (trace, _directory) = traced();
        let mut frames = Frames::new(Some(trace));
        let mut app = crate::app::images::tests::ready('b').0;
        let mut screen = Screen {
            output,
            bytes: Vec::new(),
            closed: false,
        };
        let mut terminal = Terminal::with_options(
            CrosstermBackend::new(&mut screen),
            TerminalOptions {
                viewport: Viewport::Fixed(Rect::new(0, 0, 80, 40)),
            },
        )
        .unwrap();
        let result = frames.draw_fullscreen(&mut terminal, &mut app, true);
        drop(terminal);
        assert!(screen.closed);
        let sent = String::from_utf8(screen.bytes).unwrap();
        assert_eq!(sent.matches(BEGIN).count(), 1);
        assert_eq!(sent.matches(END).count(), 1);
        if !matches!(screen.output, Output::FailImage) {
            let image = sent.find(IMAGE).unwrap();
            assert!(sent.find(BEGIN).unwrap() < image && image < sent.find(END).unwrap());
        }
        (result, recorded(trace))
    }

    #[test]
    fn fullscreen_draw_time_includes_the_closing_flush() {
        let (result, frames) = fullscreen(Output::DelayFlush);
        result.unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].cause, "resize");
        assert!(frames[0].draw_us >= HANDLING_US, "{frames:?}");
    }

    #[test]
    fn fullscreen_does_not_record_a_frame_when_the_closing_flush_fails() {
        let (result, frames) = fullscreen(Output::FailFlush);
        assert_eq!(result.unwrap_err().to_string(), "closing flush");
        assert!(frames.is_empty(), "{frames:?}");
    }

    #[test]
    fn fullscreen_does_not_record_a_frame_when_an_image_write_fails() {
        let (result, frames) = fullscreen(Output::FailImage);
        assert_eq!(result.unwrap_err().to_string(), "image write");
        assert!(frames.is_empty(), "{frames:?}");
    }

    #[test]
    fn a_frame_counts_from_the_receipt_of_its_event_and_includes_its_handling() {
        let (trace, _directory) = traced();
        let mut app = chat();
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        let mut frames = Frames::new(Some(trace));
        frames.draw(&mut terminal, &mut app, true).unwrap();
        // A key whose handling is slow and makes a frame due.
        frames.receive(Cause::Key, false);
        handle();
        frames.draw(&mut terminal, &mut app, true).unwrap();
        let recorded = recorded(trace);
        let [_, key] = recorded.as_slice() else {
            panic!("{recorded:?}");
        };
        assert_eq!(key.cause, "key");
        assert!(key.event_us >= HANDLING_US, "{key:?}");
    }

    #[test]
    fn the_earliest_event_whose_handling_made_a_frame_due_names_it() {
        let (trace, _directory) = traced();
        let mut app = chat();
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        let mut frames = Frames::new(Some(trace));
        frames.draw(&mut terminal, &mut app, true).unwrap();
        let mut dirty = false;
        // A key that changes nothing on screen.
        frames.receive(Cause::Key, dirty);
        handle();
        // An update that does, received later.
        frames.receive(Cause::Update, dirty);
        let update_at = Instant::now();
        dirty = true;
        // Settings that change the screen again: the frame was due already.
        frames.receive(Cause::Settings, dirty);
        frames.receive(Cause::Flash, dirty);
        frames.draw(&mut terminal, &mut app, dirty).unwrap();
        let since_update = perf_trace::micros(update_at.elapsed());
        // Work under way draws without an event, and an event whose
        // handling made no frame due names none.
        frames.receive(Cause::Mouse, false);
        frames.draw(&mut terminal, &mut app, false).unwrap();
        // The terminal back from a suspended job is a resize from then.
        frames.receive(Cause::Key, false);
        handle();
        frames.resumed();
        frames.draw(&mut terminal, &mut app, true).unwrap();
        let recorded = recorded(trace);
        let causes: Vec<&str> = recorded.iter().map(|frame| frame.cause.as_ref()).collect();
        assert_eq!(causes, ["resize", "update", "tick", "resize"]);
        assert!(recorded[1].event_us <= since_update, "{recorded:?}");
        assert!(recorded[1].event_us < HANDLING_US, "{recorded:?}");
        assert_eq!(recorded[2].event_us, 0);
        assert!(recorded[3].event_us < HANDLING_US, "{recorded:?}");
    }

    #[test]
    fn traced_and_untraced_frames_draw_the_same_cells() {
        let mut plain = chat();
        let mut untraced = chat();
        let mut traced = chat();
        let directory = tempfile::tempdir().unwrap();
        let trace: &'static Trace =
            Box::leak(Box::new(Trace::open(directory.path(), "tui").unwrap()));
        let mut expected = Terminal::new(TestBackend::new(100, 30)).unwrap();
        expected.draw(|frame| plain.draw(frame)).unwrap();
        let mut off = Frames::new(None);
        off.receive(Cause::Key, false);
        assert!(
            off.due.is_none() && off.received.is_none(),
            "an untraced client notes nothing"
        );
        let mut without = Terminal::new(TestBackend::new(100, 30)).unwrap();
        off.draw(&mut without, &mut untraced, true).unwrap();
        let mut on = Frames::new(Some(trace));
        // The first frame was due already, so the key does not name it.
        on.receive(Cause::Key, true);
        let mut with = Terminal::new(TestBackend::new(100, 30)).unwrap();
        on.draw(&mut with, &mut traced, true).unwrap();
        on.draw(&mut with, &mut traced, false).unwrap();
        assert_eq!(cells(&without), cells(&expected));
        assert_eq!(cells(&with), cells(&expected));

        let frames = recorded(trace);
        assert_eq!(frames.len(), 2, "{frames:?}");
        // The earliest cause names the frame; the next, with none, is a tick.
        assert_eq!(frames[0].cause, "resize");
        assert_eq!(frames[1].cause, "tick");
        assert_eq!(frames[1].event_us, 0);
        // The first frame rendered the transcript; the second reused it.
        assert_eq!(frames[0].transcript_rerenders, 1);
        assert_eq!(frames[1].transcript_rerenders, 0);
        assert!(frames[0].rows_total > 30, "{frames:?}");
        assert_eq!(frames[0].rows_total, frames[1].rows_total);
        assert!(frames.iter().all(|frame| frame.t_us > 0));
    }

    #[test]
    fn terminal_events_name_their_causes() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
        let key = Event::Key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
        let mouse = Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(Cause::of(&key), Cause::Key);
        assert_eq!(Cause::of(&mouse), Cause::Mouse);
        assert_eq!(Cause::of(&Event::Paste("x".into())), Cause::Paste);
        assert_eq!(Cause::of(&Event::Resize(80, 24)), Cause::Resize);
        let names: Vec<&str> = [
            Cause::Key,
            Cause::Mouse,
            Cause::Paste,
            Cause::Resize,
            Cause::Update,
            Cause::Tick,
            Cause::Palette,
            Cause::Logo,
            Cause::Flash,
            Cause::Settings,
        ]
        .into_iter()
        .map(Cause::as_str)
        .collect();
        assert_eq!(
            names,
            [
                "key", "mouse", "paste", "resize", "update", "tick", "palette", "logo", "flash",
                "settings"
            ]
        );
    }
}
