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
//!
//! A tick that is due waits while the terminal has sent an event the loop
//! has not handled yet, for at most [`THROTTLE`], so keys typed or pasted
//! together, which one read of the terminal returns, share one frame drawn
//! after the last of them.

use super::App;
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
    /// When a tick that was due first waited for terminal events already
    /// sent, until a tick runs or none is due.
    held: Option<Instant>,
}

impl Schedule {
    /// Notes a terminal event the loop is about to handle. A key or a paste
    /// asks for the frame due after it at once.
    pub(super) fn receive(&mut self, event: &Event) {
        if matches!(event, Event::Key(_) | Event::Paste(_)) {
            self.input = true;
        }
    }

    /// The deadline the loop waits for before its next tick, as of `now`:
    /// [`Schedule::next`]'s, or `None` while a deadline that has passed
    /// waits because the terminal has sent an event (`ready`), so the loop
    /// handles it first. A deadline waits so for at most [`THROTTLE`] after
    /// it first did, also while events keep coming, and `ready` is asked
    /// only about a deadline that has passed.
    pub(super) fn deadline(
        &mut self,
        dirty: bool,
        ticking: bool,
        now: Instant,
        ready: impl FnOnce() -> bool,
    ) -> Option<Instant> {
        let deadline = self.next(dirty, ticking, now);
        if deadline.is_none_or(|deadline| deadline > now) {
            self.held = None;
            return deadline;
        }
        let held = *self.held.get_or_insert(now);
        if now < held + THROTTLE && ready() {
            None
        } else {
            deadline
        }
    }

    /// A ready read can leave just part of a character or paste, with no
    /// event to wake the loop. Arm a timer at the original hold limit.
    #[cfg(any(test, feature = "native-secrets"))]
    pub(super) fn input_deadline(
        &mut self,
        dirty: bool,
        ticking: bool,
        now: Instant,
        ready: impl FnOnce() -> std::io::Result<bool>,
    ) -> std::io::Result<Option<Instant>> {
        let mut input = Ok(false);
        let deadline = self.deadline(dirty, ticking, now, || {
            input = ready();
            matches!(input, Ok(true))
        });
        input?;
        Ok(deadline.or_else(|| self.held.map(|start| start + THROTTLE)))
    }

    /// When the loop's next tick is due, as of `now`: `dirty` when a frame
    /// is due, `ticking` while work is under way or something is polled.
    /// `None` when neither holds. A deadline that has passed is due at
    /// once.
    fn next(&mut self, dirty: bool, ticking: bool, now: Instant) -> Option<Instant> {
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
        self.held = None;
    }

    /// A frame started at `now`.
    pub(super) fn drew(&mut self, now: Instant) {
        self.frame = Some(now);
        self.tick = Some(now);
        self.input = false;
        self.held = None;
    }
}

/// Check for pending input without consuming the next event.
pub(super) fn input_ready() -> bool {
    crate::terminal::events::input_ready().unwrap_or(false)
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
    /// These activities already draw on every work tick. Their frames
    /// can advance both logos without scheduling another redraw.
    pub(super) fn work_animates(&self) -> bool {
        self.is_working()
            || self.running_shell().is_some()
            || self.branch_summary_working()
            || self.compaction.is_some()
    }

    /// Whether the loop ticks without a frame due: while work under way
    /// animates, or while something is polled.
    pub(super) fn ticking(&self) -> bool {
        self.attachments.reading
            || self.work_animates()
            || self.goal_commands_need_tick()
            || self.chat_model_needs_tick()
            || self.settings_pending()
            || self.install_requests_pending()
            || self.probe.retry_reads
            || self.downloading_in_terminal()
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

    /// The run loop's select over terminal events that are all ready, as
    /// keys typed or pasted together arrive in one read, and its deadline:
    /// every key is handled before the one frame they share.
    #[tokio::test]
    async fn keys_read_together_share_one_frame() {
        let t0 = Instant::now();
        let mut schedule = drawn_at(t0);
        let mut sent: std::collections::VecDeque<Event> =
            std::iter::repeat_with(key).take(1_000).collect();
        let (mut handled, mut frames, mut dirty) = (0, 0, false);
        while !sent.is_empty() || dirty {
            // The keys are handled at once, so the clock stands still.
            let tick_at = schedule.deadline(dirty, false, t0, || !sent.is_empty());
            tokio::select! {
                Some(event) = async { sent.pop_front() } => {
                    schedule.receive(&event);
                    handled += 1;
                    dirty = true;
                }
                _ = until(tick_at), if tick_at.is_some() => {
                    schedule.drew(t0);
                    frames += 1;
                    dirty = false;
                }
            }
        }
        assert_eq!((handled, frames), (1_000, 1));
    }

    #[test]
    fn a_due_frame_waits_for_events_already_sent_at_most_16_ms() {
        let t0 = Instant::now();
        let mut schedule = drawn_at(t0);
        let unasked = || -> bool { panic!("a deadline ahead does not ask the terminal") };
        assert_eq!(
            schedule.deadline(true, false, t0 + ms(2), unasked),
            Some(t0 + ms(16))
        );
        // A key's frame is due at once, and waits while more has been sent.
        schedule.receive(&key());
        assert_eq!(schedule.deadline(true, false, t0 + ms(3), || true), None);
        assert_eq!(schedule.deadline(true, false, t0 + ms(18), || true), None);
        // Once nothing more has been sent it is drawn.
        assert_eq!(
            schedule.deadline(true, false, t0 + ms(18), || false),
            Some(t0 + ms(18))
        );
        // Events that keep coming hold it for at most 16 ms.
        schedule.drew(t0 + ms(18));
        schedule.receive(&key());
        assert_eq!(schedule.deadline(true, false, t0 + ms(20), || true), None);
        assert_eq!(schedule.deadline(true, false, t0 + ms(35), || true), None);
        assert_eq!(
            schedule.deadline(true, false, t0 + ms(36), || true),
            Some(t0 + ms(36))
        );
        // A work tick that is due waits too.
        schedule.ticked(t0 + ms(36));
        assert_eq!(schedule.deadline(false, true, t0 + ms(69), || true), None);
        assert_eq!(
            schedule.deadline(false, true, t0 + ms(69), || false),
            Some(t0 + ms(69))
        );
        // The limit counts from the wait of the deadline now due: a wait
        // that ended without a tick, here when a key changed nothing, does
        // not shorten the next.
        let mut schedule = drawn_at(t0);
        schedule.receive(&key());
        assert_eq!(schedule.deadline(true, false, t0 + ms(1), || true), None);
        assert_eq!(schedule.deadline(false, false, t0 + ms(2), unasked), None);
        schedule.receive(&key());
        assert_eq!(schedule.deadline(true, false, t0 + ms(30), || true), None);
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

    #[test]
    fn partial_input_cannot_extend_a_held_frame_or_tick() {
        let now = Instant::now();
        for (dirty, ticking) in [(true, false), (false, true)] {
            let mut schedule = Schedule::default();
            let limit = now + THROTTLE;
            for at in [now, now + ms(1), limit - ms(1)] {
                assert_eq!(
                    schedule
                        .input_deadline(dirty, ticking, at, || Ok(true))
                        .unwrap(),
                    Some(limit)
                );
            }
            let due = schedule
                .input_deadline(dirty, ticking, limit, || panic!("hold exhausted"))
                .unwrap();
            assert!(due.is_some_and(|deadline| deadline <= limit));
            schedule.ticked(limit);
            assert_eq!(
                schedule
                    .input_deadline(false, false, limit, || panic!("idle"))
                    .unwrap(),
                None
            );
        }
    }

    #[test]
    fn input_deadline_polls_only_when_due_and_propagates_reader_failure() {
        let now = Instant::now();
        let mut schedule = drawn_at(now);
        assert_eq!(
            schedule
                .input_deadline(true, false, now, || panic!("future frame"))
                .unwrap(),
            Some(now + THROTTLE)
        );
        schedule.receive(&key());
        let error = schedule
            .input_deadline(true, false, now, || {
                Err(std::io::ErrorKind::BrokenPipe.into())
            })
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
        assert_eq!(
            schedule
                .input_deadline(true, false, now, || Ok(false))
                .unwrap(),
            Some(now)
        );
    }
}
