//! Only the foreground loop reads terminal events. A cancelled wait leaves
//! no reader running when a helper or the external editor owns the tty.
use super::readiness::{Readiness, connected, retry_interrupted};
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
    // A hung-up terminal can remain readable and retain its old mode.
    retry_interrupted(|| {
        connected(input.as_fd())?;
        rustix::termios::tcgetattr(&input)?;
        Ok(())
    })?;
    if saved.contains(OFlags::NONBLOCK) {
        return read();
    }
    fcntl_setfl(&input, saved | OFlags::NONBLOCK)?;
    let result = read();
    fcntl_setfl(&input, saved)?;
    result
}

// Crossterm's poll backend bounds reads even when the terminal closes
// inside the decoder. A zero timeout skips its buffered events entirely.
// Keep this short. Readiness handles the actual wait for new input.
pub(super) fn poll_input() -> io::Result<bool> {
    const BUDGET: Duration = Duration::from_micros(100);
    let start = std::time::Instant::now();
    let ready = event::poll(BUDGET)?;
    // If preempted before the decoder could check its own queue, there
    // may be no more kernel input to wake us. Give it one more chance.
    if !ready && start.elapsed() >= BUDGET * 2 {
        return event::poll(BUDGET);
    }
    Ok(ready)
}

#[cfg(test)]
thread_local! {
    pub(crate) static INPUT_CHECKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(crate) fn input_ready() -> io::Result<bool> {
    #[cfg(test)]
    INPUT_CHECKS.set(INPUT_CHECKS.get() + 1);
    nonblocking(poll_input)
}

impl Events {
    pub(crate) fn new() -> io::Result<Self> {
        // Register the decoder's SIGWINCH pipe before the Tokio wake.
        // Otherwise a thread can wake, find the pipe empty and park until
        // another key press. A bounded poll keeps any queued keys intact.
        input_ready()?;
        Ok(Self {
            ready: readiness().ok(),
            resized: signal(SignalKind::window_change())?,
        })
    }

    // Only after input_ready returned true, with no intervening reader.
    pub(crate) fn read_buffered(&mut self) -> io::Result<Event> {
        event::read()
    }

    pub(crate) async fn next(&mut self) -> Option<io::Result<Event>> {
        loop {
            // Check the decoder first. One kernel read can contain a
            // whole paste, several keys, or just part of an escape sequence.
            match input_ready() {
                Ok(true) => return Some(self.read_buffered()),
                Err(error) => return Some(Err(error)),
                Ok(false) => (),
            }
            let Some(ready) = &mut self.ready else {
                // If the readiness helper cannot watch its extra descriptors,
                // keep using the foreground decoder on its own.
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
