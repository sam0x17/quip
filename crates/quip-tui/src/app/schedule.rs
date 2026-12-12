//! When the run loop draws (performance design R-P1).
//!
//! A key or a paste whose handling leaves a frame due is drawn at once, ahead
//! of a frame already waiting for the throttle. Every other change, such as
//! the network worker's updates, the logo's next face, a settings outcome, a
//! new terminal size or the mouse, is drawn at most once per [`THROTTLE`]: at
//! once when the last frame is older than that, otherwise when it is that
//! old, so changes that arrive within one interval share a frame.
//!
//! While work is under way (a turn, a shell, a branch summary, a compaction,
//! a probe's loader) or something is polled (terminal color replies, a
//! settings save, the model catalog, a reload, a picker flash, patches the
//! chat waits for), the loop also ticks [`WORK_INTERVAL`] after its last
//! tick or frame. A tick polls, and draws while work is under way, so its
//! spinners and clocks move. With no frame due and nothing under way the
//! loop sets no timer: an idle chat draws nothing.

use super::App;
use crate::palette::Probe;
use crossterm::event::Event;
use std::time::{Duration, Instant};

/// The shortest time between two frames when the second is not a key's.
pub(super) const THROTTLE: Duration = Duration::from_millis(16);

/// The time between ticks while work is under way or something is polled.
pub(super) const WORK_INTERVAL: Duration = Duration::from_millis(33);

/// The run loop's frame and tick times.
#[derive(Debug, Default)]
pub(super) struct Schedule {
    /// When the last frame started.
    frame: Option<Instant>,
    /// When the last tick ran, whether it drew or not.
    tick: Option<Instant>,
    /// A key or a paste was handled while a frame was due, or made one due.
    input: bool,
}

impl Schedule {
    /// Notes a terminal event the loop is about to handle. A key or a paste
    /// asks for the frame due after it at once.
    pub(super) fn receive(&mut self, event: &Event) {
        if matches!(event, Event::Key(_) | Event::Paste(_)) {
            self.input = true;
        }
    }

    /// When the loop's next tick is due, as of `now`: `dirty` when a frame
    /// is due, `ticking` while work is under way or something is polled.
    /// `None` when neither holds. A deadline that has passed is due at
    /// once.
    pub(super) fn next(&mut self, dirty: bool, ticking: bool, now: Instant) -> Option<Instant> {
        if !dirty {
            // A key that changed nothing asks for no frame, and the next
            // change waits for the throttle as any other does.
            self.input = false;
        }
        let frame = dirty.then(|| match self.frame {
            Some(last) if !self.input => last + THROTTLE,
            _ => now,
        });
        let tick = ticking.then(|| self.tick.map_or(now, |last| last + WORK_INTERVAL));
        match (frame, tick) {
            (Some(frame), Some(tick)) => Some(frame.min(tick)),
            (frame, tick) => frame.or(tick),
        }
    }

    /// The loop ticked at `now`.
    pub(super) fn ticked(&mut self, now: Instant) {
        self.tick = Some(now);
    }

    /// A frame started at `now`.
    pub(super) fn drew(&mut self, now: Instant) {
        self.frame = Some(now);
        self.tick = Some(now);
        self.input = false;
    }
}

/// Waits until `deadline`, or forever without one. A deadline that has
/// passed is ready on the first poll, without the runtime's timer, which
/// would add up to a millisecond to a key's frame.
pub(super) async fn until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) if deadline <= Instant::now() => {}
        Some(deadline) => tokio::time::sleep_until(deadline.into()).await,
        None => std::future::pending().await,
    }
}

impl App {
    /// Whether the loop ticks without a frame due: while work under way
    /// animates, or while something is polled. `probe` is the terminal's
    /// color probe.
    pub(super) fn ticking(&self, probe: &Probe) -> bool {
        self.is_working()
            || self.running_shell().is_some()
            || self.branch_summary_working()
            || self.compaction.is_some()
            || probe.needs_tick()
            || self.settings_pending()
            || self.model_catalog_reading()
            || self.preference_writes.saving()
            || self.reloading()
            || self.picker_flash.is_some()
            || self.prefetch.is_some()
            || self.probe_animating()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
    use futures_util::FutureExt;

    fn ms(value: u64) -> Duration {
        Duration::from_millis(value)
    }

    fn key() -> Event {
        Event::Key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE))
    }

    fn mouse() -> Event {
        Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        })
    }

    /// A schedule whose last frame started at `t0`, read from a clock the
    /// test moves by hand.
    fn drawn_at(t0: Instant) -> Schedule {
        let mut schedule = Schedule::default();
        schedule.drew(t0);
        schedule
    }

    #[test]
    fn the_first_frame_is_drawn_at_once() {
        let t0 = Instant::now();
        let mut schedule = Schedule::default();
        assert_eq!(schedule.next(true, false, t0), Some(t0));
        assert_eq!(schedule.next(true, true, t0), Some(t0));
    }

    #[test]
    fn a_key_is_drawn_at_once_also_right_after_a_frame() {
        let t0 = Instant::now();
        for event in [key(), Event::Paste("pasted".into())] {
            let mut schedule = drawn_at(t0);
            schedule.receive(&event);
            assert_eq!(schedule.next(true, false, t0 + ms(1)), Some(t0 + ms(1)));
            // While work ticks the loop, too.
            let mut schedule = drawn_at(t0);
            schedule.receive(&event);
            assert_eq!(schedule.next(true, true, t0 + ms(1)), Some(t0 + ms(1)));
        }
    }

    #[test]
    fn other_changes_wait_until_the_last_frame_is_16_ms_old() {
        let t0 = Instant::now();
        let mut schedule = drawn_at(t0);
        // An update, the mouse, a resize: none is a key.
        schedule.receive(&mouse());
        schedule.receive(&Event::Resize(80, 24));
        assert_eq!(schedule.next(true, false, t0 + ms(3)), Some(t0 + ms(16)));
        // Further changes before then share that frame.
        assert_eq!(schedule.next(true, false, t0 + ms(9)), Some(t0 + ms(16)));
        // A change after the last frame is older than the throttle is drawn
        // at once: its deadline has passed.
        let late = t0 + ms(40);
        let deadline = schedule.next(true, false, late).unwrap();
        assert!(deadline <= late);
        schedule.drew(late);
        assert_eq!(
            schedule.next(true, false, late + ms(1)),
            Some(late + ms(16))
        );
    }

    #[test]
    fn a_key_preempts_a_frame_waiting_for_the_throttle() {
        let t0 = Instant::now();
        let mut schedule = drawn_at(t0);
        assert_eq!(schedule.next(true, false, t0 + ms(2)), Some(t0 + ms(16)));
        // The key is drawn with the change waiting before it, whether its
        // handling changed the screen or not: a frame is due either way.
        schedule.receive(&key());
        assert_eq!(schedule.next(true, false, t0 + ms(4)), Some(t0 + ms(4)));
        // The frame after the key's waits for the throttle again.
        schedule.drew(t0 + ms(4));
        assert_eq!(schedule.next(true, false, t0 + ms(5)), Some(t0 + ms(20)));
    }

    #[test]
    fn a_key_that_changes_nothing_asks_for_no_frame() {
        let t0 = Instant::now();
        let mut schedule = drawn_at(t0);
        schedule.receive(&key());
        assert_eq!(schedule.next(false, false, t0 + ms(1)), None);
        // A change that follows waits for the throttle.
        assert_eq!(schedule.next(true, false, t0 + ms(2)), Some(t0 + ms(16)));
    }

    #[test]
    fn an_idle_chat_sets_no_timer() {
        let t0 = Instant::now();
        let mut schedule = drawn_at(t0);
        assert_eq!(schedule.next(false, false, t0 + ms(500)), None);
    }

    #[test]
    fn work_under_way_ticks_33_ms_after_the_last_tick_or_frame() {
        let t0 = Instant::now();
        let mut schedule = Schedule::default();
        // The first tick is at once.
        assert_eq!(schedule.next(false, true, t0), Some(t0));
        schedule.ticked(t0);
        assert_eq!(schedule.next(false, true, t0 + ms(1)), Some(t0 + ms(33)));
        // A tick that drew also counts as a frame.
        schedule.drew(t0 + ms(33));
        assert_eq!(schedule.next(false, true, t0 + ms(34)), Some(t0 + ms(66)));
        // A change in between is drawn 16 ms after that frame, and the next
        // tick comes 33 ms after it.
        assert_eq!(schedule.next(true, true, t0 + ms(40)), Some(t0 + ms(49)));
        schedule.drew(t0 + ms(49));
        assert_eq!(schedule.next(false, true, t0 + ms(50)), Some(t0 + ms(82)));
        // A tick that only polled moves the next tick, not the throttle.
        schedule.ticked(t0 + ms(82));
        assert_eq!(schedule.next(false, true, t0 + ms(83)), Some(t0 + ms(115)));
        assert_eq!(schedule.next(true, true, t0 + ms(83)), Some(t0 + ms(65)));
    }

    /// The logo's faces, drawn as the run loop draws them: each face change
    /// makes a frame due, the loop sleeps until the next face, and nothing
    /// else changes. Every face is drawn when it is due, on the logo's own
    /// cadence (a 1,750 ms hold, then 75 ms faces).
    #[test]
    fn the_logo_keeps_its_cadence() {
        let started = Instant::now();
        let (_, hold) = super::super::logo_timing(Duration::ZERO);
        let (_, step) = super::super::logo_timing(hold);
        let faces = super::super::render::LOGO_FRAMES as u32;
        let period = hold - step + step * faces;
        let mut schedule = Schedule::default();
        let mut now = started;
        let mut shown = usize::MAX;
        let mut dirty = false;
        let mut frames = Vec::new();
        while now < started + period * 2 {
            let (face, next_face) = super::super::logo_timing(now - started);
            if face != shown {
                shown = face;
                dirty = true;
            }
            match schedule.next(dirty, false, now) {
                Some(deadline) if deadline <= now => {
                    schedule.ticked(now);
                    schedule.drew(now);
                    frames.push((now - started, face));
                    dirty = false;
                }
                Some(deadline) => now = deadline.min(now + next_face),
                None => now += next_face,
            }
        }
        let mut expected = Vec::new();
        for turn in 0..2 {
            let start = period * turn;
            expected.push((start, 0));
            for face in 1..faces {
                expected.push((start + hold + step * (face - 1), face as usize));
            }
        }
        assert_eq!(frames, expected);
    }

    #[tokio::test]
    async fn a_passed_deadline_is_ready_without_the_timer() {
        let now = Instant::now();
        assert_eq!(until(Some(now)).now_or_never(), Some(()));
        assert_eq!(until(Some(now - ms(5))).now_or_never(), Some(()));
        assert_eq!(until(Some(now + ms(10_000))).now_or_never(), None);
        assert_eq!(until(None).now_or_never(), None);
        // A deadline ahead is reached.
        until(Some(Instant::now() + ms(5))).await;
    }
}
