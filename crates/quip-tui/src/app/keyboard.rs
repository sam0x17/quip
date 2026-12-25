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

impl Events {
    pub(super) fn standard(&self) -> bool {
        matches!(self, Self::Standard(_))
    }

    pub(super) async fn next(&mut self) -> io::Result<Option<Incoming>> {
        match self {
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

    pub(super) fn deadline(
        &mut self,
        app: &mut App,
        schedule: &mut schedule::Schedule,
        dirty: &mut bool,
        palette_ready: bool,
    ) -> io::Result<Option<Instant>> {
        match self {
            Self::Standard(_) => Ok(schedule.deadline(
                *dirty,
                app.ticking() || !palette_ready,
                Instant::now(),
                || !app.gent.reader_paused() && schedule::input_ready(),
            )),
            #[cfg(any(test, feature = "native-secrets"))]
            Self::Protected(source, _) => {
                *dirty |= source.prepare(app)?;
                source.deadline(app, schedule, *dirty, app.ticking())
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
