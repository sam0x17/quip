//! Capture one protected field before the text editor can see its value.
//! The caller consumes the reserved introducer and supplies whole UTF-8
//! chunks. Only a closed literal returns control to ordinary text.

mod buffer;
mod decode;
mod edit;
mod escape;
mod paste;
pub(crate) use super::markers::Rejected;
use super::markers::{MARKER, TICK};
use buffer::Buffer;
pub(crate) use edit::{
    Candidate, CommandClient, CommandDraft, Feedback, Field, Input, Reading, ReviewView,
};
#[cfg(test)]
pub(crate) use edit::{Consent, Prompt, Reservation, Review, ReviewClient};

/// One public prompt, submitted once on the original review connection.
#[cfg(test)]
pub(crate) type TurnSender = tokio::sync::oneshot::Sender<TurnStart>;

#[cfg(test)]
pub(crate) struct TurnStart {
    pub(crate) request: Box<quip_types::CommandRequest>,
    pub(crate) reply:
        tokio::sync::oneshot::Sender<Result<quip_types::ServerResult, quip_runtime::RuntimeError>>,
}

#[cfg(test)]
pub(crate) fn pair() -> std::io::Result<(std::os::fd::OwnedFd, std::os::fd::OwnedFd)> {
    super::readiness::reader::tests::pair()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Field,
    Opening,
    TwoTicks,
    Inline,
    Fence(u8),
    Closed,
    Rejected,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Syntax {
    Inline,
    Fence,
    Command,
}

struct Capture {
    syntax: Syntax,
    mode: Mode,
    value: Buffer,
}

/// An in-flight review poll owns its socket. Only a local deadline can
/// retire that socket without also invalidating independent draft values.
#[cfg(test)]
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ReviewWaitError {
    Expired,
    Rejected,
}

#[cfg(test)]
impl From<Rejected> for ReviewWaitError {
    fn from(_: Rejected) -> Self {
        Self::Rejected
    }
}

impl Capture {
    /// Start after the separator of the command, or after bare command Enter.
    fn field() -> Self {
        Self {
            syntax: Syntax::Command,
            mode: Mode::Field,
            value: Buffer::new(),
        }
    }

    /// Start after the first opening backtick. Masking starts immediately.
    fn literal() -> Self {
        Self {
            syntax: Syntax::Inline,
            mode: Mode::Opening,
            value: Buffer::new(),
        }
    }

    /// The remainder, if present, starts after a complete closing delimiter.
    /// A paste cannot submit a field, even if the last character is Enter.
    fn feed<'a>(&mut self, text: &'a str) -> Result<Option<&'a str>, Rejected> {
        if matches!(self.mode, Mode::Closed | Mode::Rejected) {
            return self.reject();
        }
        for (index, ch) in text.char_indices() {
            let end = index + ch.len_utf8();
            let scalar = &text.as_bytes()[index..end];
            match (self.mode, ch) {
                (Mode::Opening, TICK) => self.mode = Mode::TwoTicks,
                (Mode::TwoTicks, TICK) => {
                    self.syntax = Syntax::Fence;
                    self.mode = Mode::Fence(0);
                }
                (Mode::Inline, TICK) | (Mode::Fence(2), TICK) => {
                    self.close()?;
                    return Ok(Some(&text[end..]));
                }
                (Mode::Fence(n), TICK) => self.mode = Mode::Fence(n + 1),
                (Mode::Fence(n), _) => {
                    // One or two backticks inside a fence are data unless
                    // a third follows, even across paste or key boundaries.
                    if !self.value.push(&[TICK as u8; 2][..usize::from(n)])
                        || !self.value.push(scalar)
                    {
                        return self.reject();
                    }
                    self.mode = Mode::Fence(0);
                }
                (Mode::Opening | Mode::Inline | Mode::Field, _) => {
                    if ch.is_control() || !self.value.push(scalar) {
                        return self.reject();
                    }
                    if self.mode == Mode::Opening {
                        self.mode = Mode::Inline;
                    }
                }
                _ => return self.reject(),
            }
        }
        Ok(None)
    }

    fn backspace(&mut self) {
        match self.mode {
            Mode::Fence(n @ 1..=2) => self.mode = Mode::Fence(n - 1),
            Mode::TwoTicks => self.mode = Mode::Opening,
            Mode::Field => self.value.pop_char(),
            Mode::Inline => {
                self.value.pop_char();
                if self.value.is_empty() {
                    self.mode = Mode::Opening;
                }
            }
            Mode::Fence(0) => {
                self.value.pop_char();
                // Erasing a scalar immediately after one or two ticks
                // makes those ticks a possible closing delimiter again.
                let mut ticks = 0;
                while ticks < 2 && self.value.as_bytes().ends_with(b"`") {
                    self.value.pop_char();
                    ticks += 1;
                }
                self.mode = Mode::Fence(ticks);
            }
            _ => {}
        }
    }

    fn submit(&mut self) -> Result<(), Rejected> {
        match self.mode {
            Mode::Field => self.close(),
            Mode::Closed => Ok(()),
            _ => self.reject(),
        }
    }

    fn close(&mut self) -> Result<(), Rejected> {
        // If a closing delimiter could open another literal, a missing
        // closer would expose that second value. Use the dedicated field
        // for values ending in the reserved introducer.
        if self.value.is_empty()
            || (self.mode != Mode::Field && self.value.as_bytes().ends_with(MARKER.as_bytes()))
        {
            return self.reject();
        }
        self.mode = Mode::Closed;
        Ok(())
    }

    fn reject<T>(&mut self) -> Result<T, Rejected> {
        self.value.clear();
        self.mode = Mode::Rejected;
        Err(Rejected)
    }
}

#[cfg(test)]
mod tests;
