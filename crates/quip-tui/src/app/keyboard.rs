//! One terminal reader for the lifetime of an interactive client. Resume
//! must use the original mode before any code can poll for keystrokes.

use super::{App, Event, schedule};
use crate::terminal::events::Events as StandardEvents;
use std::{io, time::Instant};

#[cfg(any(test, feature = "native-secrets"))]
use super::{Signal, SignalKind, protected::Source, signal};

#[derive(Clone, Copy)]
pub(super) enum Mode {
    Standard,
    #[cfg(any(test, feature = "native-secrets"))]
    Protected,
    #[cfg(test)]
    CaptureFixture,
}

pub(super) enum Events {
    Standard(StandardEvents),
    #[cfg(any(test, feature = "native-secrets"))]
    Protected(Box<Source>, Signal),
}

pub(super) enum Incoming {
    Event(Event),
    #[cfg(any(test, feature = "native-secrets"))]
    Readable,
    #[cfg(any(test, feature = "native-secrets"))]
    Review(Box<Result<super::protected::Transition, crate::terminal::input::Rejected>>),
}

impl Mode {
    pub(super) fn open(self, _app: &mut App) -> io::Result<Events> {
        match self {
            Self::Standard => Ok(Events::Standard(StandardEvents::new()?)),
            #[cfg(any(test, feature = "native-secrets"))]
            Self::Protected => Ok(Events::Protected(
                Box::new(Source::foreground(_app)?),
                signal(SignalKind::window_change())?,
            )),
            #[cfg(test)]
            Self::CaptureFixture => {
                let mut source = Source::foreground(_app)?;
                source.capture_fixture();
                Ok(Events::Protected(
                    Box::new(source),
                    signal(SignalKind::window_change())?,
                ))
            }
        }
    }
}

pub(super) struct Wait {
    pub(super) tick_at: Option<Instant>,
    input: Input,
}

#[derive(Debug, PartialEq, Eq)]
enum Input {
    Check,
    Buffered,
    Skip,
}

impl Wait {
    pub(super) fn read_input(&self) -> bool {
        self.input != Input::Skip
    }
}

// A due tick checks the standard decoder for buffered keys. Reuse that
// result for this select only. If another branch wins, the decoder still
// owns the event. Leave errors to the normal event reader.
fn standard_wait(
    schedule: &mut schedule::Schedule,
    dirty: bool,
    ticking: bool,
    now: Instant,
    ready: impl FnOnce() -> io::Result<bool>,
) -> Wait {
    let mut input = Input::Check;
    let tick_at = schedule.deadline(dirty, ticking, now, || {
        input = match ready() {
            Ok(true) => Input::Buffered,
            Ok(false) => Input::Skip,
            Err(_) => Input::Check,
        };
        input == Input::Buffered
    });
    Wait { tick_at, input }
}

impl Events {
    pub(super) fn standard(&self) -> bool {
        matches!(self, Self::Standard(_))
    }

    pub(super) async fn next(&mut self, wait: Wait) -> io::Result<Option<Incoming>> {
        match self {
            Self::Standard(events) if wait.input == Input::Buffered => {
                events.read_buffered().map(Incoming::Event).map(Some)
            }
            Self::Standard(events) => events
                .next()
                .await
                .transpose()
                .map(|e| e.map(Incoming::Event)),
            #[cfg(any(test, feature = "native-secrets"))]
            Self::Protected(source, resize) => tokio::select! {
                resized = resize.recv() => {
                    source.clear_visible_choice();
                    if resized.is_none() {
                        return Err(io::Error::other("Window notification channel closed"));
                    }
                    let (width, height) = source.size()?.unwrap_or_default();
                    Ok(Some(Incoming::Event(Event::Resize(width, height))))
                }
                change = source.activity() => Ok(Some(match change? {
                    Some(result) => Incoming::Review(result),
                    None => Incoming::Readable,
                })),
            },
        }
    }

    pub(super) fn wait(
        &mut self,
        app: &mut App,
        schedule: &mut schedule::Schedule,
        dirty: &mut bool,
        palette_ready: bool,
    ) -> io::Result<Wait> {
        match self {
            Self::Standard(_) => Ok(standard_wait(
                schedule,
                *dirty,
                app.ticking() || !palette_ready,
                Instant::now(),
                || {
                    if app.gent.reader_paused() {
                        Ok(false)
                    } else {
                        crate::terminal::events::input_ready()
                    }
                },
            )),
            #[cfg(any(test, feature = "native-secrets"))]
            Self::Protected(source, _) => {
                *dirty |= source.prepare(app)?;
                let tick_at = source.deadline(app, schedule, *dirty, app.ticking())?;
                Ok(Wait {
                    tick_at,
                    input: Input::Check,
                })
            }
        }
    }

    pub(super) fn can_reopen(&mut self, _app: &mut App) -> io::Result<bool> {
        match self {
            Self::Standard(_) => Ok(!schedule::input_ready()),
            #[cfg(any(test, feature = "native-secrets"))]
            Self::Protected(source, _) => source.can_release(_app),
        }
    }

    #[cfg(any(test, feature = "native-secrets"))]
    pub(super) async fn finish(
        self,
        app: &mut App,
        terminal: &mut super::TerminalGuard,
    ) -> Result<(), super::TuiError> {
        if let Self::Protected(mut source, mut resize) = self {
            source.withdraw(app)?;
            source.drain(app, terminal, &mut resize).await?;
        }
        Ok(())
    }

    #[cfg(any(test, feature = "native-secrets"))]
    pub(super) async fn dispatch(
        &mut self,
        app: &mut App,
        actions: &super::mpsc::Sender<super::Action>,
        schedule: &mut schedule::Schedule,
    ) -> io::Result<(bool, bool)> {
        let Self::Protected(source, _) = self else {
            return Err(io::Error::other("Unexpected terminal input notification"));
        };
        if source.size()?.is_none() {
            source.interrupt(app)?;
        }
        source.dispatch_ready(app, actions, schedule).await
    }
}

// Exercise the ordinary read path inside the isolated handoff fixture.
#[cfg(test)]
pub(crate) async fn read_after_cancelled_wait(reader: StandardEvents) -> (StandardEvents, Event) {
    use crate::terminal::events::{INPUT_CHECKS, input_ready};
    use std::time::Duration;

    let mut events = Events::Standard(reader);
    let mut schedule = schedule::Schedule::default();
    // Even a single write can reach the terminal in pieces.
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        let wait = standard_wait(&mut schedule, true, false, Instant::now(), input_ready);
        if wait.input == Input::Buffered {
            // Cancel before the first poll, as when a signal wins.
            drop(events.next(wait));
            break;
        }
        assert!(Instant::now() < deadline);
        schedule.ticked(Instant::now());
        tokio::task::yield_now().await;
    }
    schedule.ticked(Instant::now());
    let wait = standard_wait(&mut schedule, true, false, Instant::now(), input_ready);
    assert_eq!(wait.input, Input::Buffered);
    let checks = INPUT_CHECKS.get();
    let Some(Incoming::Event(key)) = events.next(wait).await.unwrap() else {
        panic!("expected a buffered key");
    };
    assert_eq!(INPUT_CHECKS.get(), checks);
    let Events::Standard(reader) = events else {
        unreachable!();
    };
    (reader, key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_due_tick_with_an_empty_decoder_skips_the_second_poll() {
        // An empty decoder skips the reader altogether. A positive
        // check keeps the reader eligible with a buffered event.
        let mut schedule = schedule::Schedule::default();
        let now = Instant::now();
        let mut polls = 0;
        let mut wait = |ready| {
            standard_wait(&mut schedule, true, false, now, || {
                polls += 1;
                ready
            })
        };
        let empty = wait(Ok(false));
        assert!(!empty.read_input());
        assert_eq!(empty.tick_at, Some(now));
        // Another select branch won, then two keys arrived. Keep
        // draining those keys even though the frame is already due.
        for _ in 0..2 {
            let key = wait(Ok(true));
            assert!(key.read_input());
            assert_eq!(key.tick_at, None);
        }
        let error = wait(Err(io::ErrorKind::BrokenPipe.into()));
        assert_eq!(error.input, Input::Check);
        assert_eq!(error.tick_at, Some(now));
        assert_eq!(polls, 4);

        // The throttle expired while input kept arriving. Both the
        // frame and the reader must remain eligible without probing.
        let limit = now + schedule::THROTTLE;
        let held = standard_wait(&mut schedule, true, false, limit, || {
            panic!("hold exhausted")
        });
        assert_eq!(held.input, Input::Check);
        assert_eq!(held.tick_at, Some(limit));
        schedule.drew(limit);
        let later = standard_wait(&mut schedule, true, false, limit, || panic!("early poll"));
        assert_eq!(later.input, Input::Check);
        assert_eq!(later.tick_at, Some(limit + schedule::THROTTLE));
        let idle = standard_wait(&mut schedule, false, false, limit, || panic!("idle"));
        assert_eq!(idle.input, Input::Check);
        assert_eq!(idle.tick_at, None);
    }

    #[test]
    fn a_buffered_event_is_ready_only_for_the_select_that_checked_it() {
        let mut schedule = schedule::Schedule::default();
        let now = Instant::now();
        let first = standard_wait(&mut schedule, true, false, now, || Ok(true));
        assert_eq!(first.input, Input::Buffered);
        assert_eq!(first.tick_at, None);
        // A different branch won and drew a frame. Until the next
        // deadline there is no readiness proof for a synchronous read.
        schedule.drew(now);
        let next = standard_wait(&mut schedule, true, false, now, || panic!("early poll"));
        assert_eq!(next.input, Input::Check);
        assert_eq!(next.tick_at, Some(now + schedule::THROTTLE));
    }
}
