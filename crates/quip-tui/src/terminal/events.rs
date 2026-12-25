//! Only the foreground loop reads terminal events. A cancelled wait leaves
//! no reader running when a helper or the external editor owns the tty.
use super::readiness::Readiness;
use crossterm::event::{self, Event};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use std::{io, os::fd::AsFd, sync::Arc, time::Duration};
use tokio::signal::unix::{Signal, SignalKind, signal};

pub(crate) struct Events {
    ready: Option<Readiness>,
    resized: Signal,
}

fn readiness() -> io::Result<Readiness> {
    let input = io::stdin();
    if !rustix::termios::isatty(&input) {
        return Err(io::Error::other("No input terminal"));
    }
    Readiness::new(Arc::new(input.as_fd().try_clone_to_owned()?))
}

// A short read can leave the decoder inside a bracketed paste. Bound
// its next read to the synchronous poll. Restore flags before yielding.
pub(super) fn nonblocking<T>(read: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    let input = io::stdin();
    let saved = fcntl_getfl(&input)?;
    // A hung-up terminal may keep reporting readable EOF. Never enter
    // the decoder's partial-input loop after the tty has gone away.
    rustix::termios::tcgetattr(&input)?;
    if saved.contains(OFlags::NONBLOCK) {
        return read();
    }
    fcntl_setfl(&input, saved | OFlags::NONBLOCK)?;
    let result = read();
    fcntl_setfl(&input, saved)?;
    result
}

pub(crate) fn input_ready() -> io::Result<bool> {
    nonblocking(|| event::poll(Duration::ZERO))
}

impl Events {
    pub(crate) fn new() -> io::Result<Self> {
        // Register the decoder's SIGWINCH pipe before the Tokio wake.
        // Otherwise a thread can wake, find the pipe empty and park until
        // another key press. A zero-time poll keeps any queued keys intact.
        input_ready()?;
        Ok(Self {
            ready: readiness().ok(),
            resized: signal(SignalKind::window_change())?,
        })
    }

    pub(crate) async fn next(&mut self) -> Option<io::Result<Event>> {
        loop {
            // Check the decoder first. One kernel read can contain a
            // whole paste, several keys, or just part of an escape sequence.
            match input_ready() {
                Ok(true) => return Some(event::read()),
                Err(error) => return Some(Err(error)),
                Ok(false) => (),
            }
            let Some(ready) = &mut self.ready else {
                // File descriptors above the platform select limit still
                // use the same decoder and single owner.
                tokio::time::sleep(Duration::from_millis(16)).await;
                continue;
            };
            tokio::select! {
                changed = self.resized.recv() => { changed?; }
                readable = ready.ready() => {
                    if let Err(error) = readable.and_then(|()|ready.rearm()) {
                        return Some(Err(error));
                    }
                }
            }
        }
    }
}
