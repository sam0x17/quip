//! The terminal client's frames in the performance trace (performance design
//! 4.11 and budget B2f).
//!
//! The run loop notes what made a frame due ([`Frames::due`]); the earliest
//! cause since the last frame names the frame, and its receipt starts the
//! frame's latency. A frame drawn only because work is under way, with no
//! cause noted, is a `tick`. Without a trace every method returns at once,
//! and a frame draws exactly what it drew before.

use super::App;
use crate::transcript::Transcript;
use crossterm::event::Event;
use quip_runtime::perf_trace::{self, Record, Trace};
use ratatui::{Terminal, backend::Backend};
use std::time::Instant;

/// What made a frame due.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Cause {
    Key,
    Mouse,
    Paste,
    /// A new terminal size, the first frame, and the frame after the
    /// terminal is taken back from a suspended job or an external editor:
    /// each paints the whole screen.
    Resize,
    /// The network worker's updates, and completions that arrive later.
    Update,
    /// Work under way, and timers such as the close hint's.
    Tick,
    Palette,
    Logo,
    Flash,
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

/// The run loop's frame records.
pub(super) struct Frames {
    trace: Option<&'static Trace>,
    /// The earliest cause since the last frame, and when it arrived.
    due: Option<(Cause, Instant)>,
    /// The transcript's render count after the last frame.
    renders: u64,
}

impl Frames {
    pub(super) fn new(trace: Option<&'static Trace>) -> Self {
        Self {
            trace,
            due: None,
            renders: 0,
        }
    }

    /// Notes that `cause` made a frame due, unless an earlier cause did.
    pub(super) fn due(&mut self, cause: Cause) {
        if self.trace.is_some() && self.due.is_none() {
            self.due = Some((cause, Instant::now()));
        }
    }

    /// [`due`](Self::due) when `changed`.
    pub(super) fn due_if(&mut self, changed: bool, cause: Cause) {
        if changed {
            self.due(cause);
        }
    }

    /// Starts a frame.
    pub(super) fn begin(&mut self) -> Frame {
        let Some(trace) = self.trace else {
            return Frame { timing: None };
        };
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

    /// Records `frame` once it is on the terminal.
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

    /// Draws the fullscreen view as one frame.
    pub(super) fn draw<B: Backend>(
        &mut self,
        terminal: &mut Terminal<B>,
        app: &mut App,
    ) -> Result<(), B::Error> {
        let mut frame = self.begin();
        terminal.draw(|surface| frame.build(|| app.draw(surface)))?;
        self.end(frame, &app.transcript, app.logo_visible);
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
        off.due(Cause::Key);
        assert!(off.due.is_none(), "an untraced client notes nothing");
        let mut without = Terminal::new(TestBackend::new(100, 30)).unwrap();
        off.draw(&mut without, &mut untraced).unwrap();
        let mut on = Frames::new(Some(trace));
        on.due(Cause::Resize);
        on.due(Cause::Key);
        let mut with = Terminal::new(TestBackend::new(100, 30)).unwrap();
        on.draw(&mut with, &mut traced).unwrap();
        on.draw(&mut with, &mut traced).unwrap();
        assert_eq!(cells(&without), cells(&expected));
        assert_eq!(cells(&with), cells(&expected));

        trace.finish();
        let frames: Vec<perf_trace::Frame> = perf_trace::read_file(trace.path())
            .unwrap()
            .into_iter()
            .filter_map(|record| match record.unwrap() {
                Record::Frame(frame) => Some(frame),
                _ => None,
            })
            .collect();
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
