//! One insertion, from its first key or paste chunk through the last
//! literal. Only a successful transaction can leave the input handler.

mod composer;
mod draft;
mod entry;
mod slots;
pub(crate) use composer::{Candidate, Field, Input, Reading};
pub(crate) use entry::Feedback;
#[cfg(test)]
pub(crate) use slots::access::live::{Reservation, ReviewClient};
#[cfg(test)]
pub(crate) use slots::access::review::{Consent, Prompt, Review};
pub(crate) use slots::access::{CommandClient, CommandDraft, View as ReviewView};

use super::{Buffer, Capture, MARKER, Mode, Rejected, Syntax};

use crate::terminal::markers::{COMMAND, Pending, Prefix};
const MAX_VALUES: usize = quip_types::secret_use::MAX_REFERENCES;

// The editor also checks the final draft size including existing text and
// opaque references. Bound the transaction before the editor sees it.
const MAX_TEXT_BYTES: usize = 4 * 1024 * 1024;

/// Text is safe to insert. A value must be moved into local storage, with
/// only the corresponding opaque reference inserted into the draft.
enum Part {
    Text(String),
    Value(Syntax, Buffer),
}

struct Edit {
    /// Overlap with a marker already typed immediately before the selection.
    remove_before: usize,
    parts: Vec<Part>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReturnKey {
    OpenField,
    SealField,
    Newline,
    Ordinary,
    Reject,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Indicator {
    Ordinary,
    Secret,
    Rejected,
}

struct Transaction {
    available: bool,
    prefix: Prefix,
    pending: Pending,
    capture: Option<Capture>,
    edit: Edit,
    ordinary: String,
    count: usize,
    text_bytes: usize,
    rejected: bool,
}

impl Transaction {
    fn new(before: &str, available: bool) -> Self {
        Self {
            available,
            prefix: Prefix::at_cursor(before),
            pending: Pending::default(),
            capture: None,
            edit: Edit {
                remove_before: 0,
                parts: Vec::new(),
            },
            ordinary: String::new(),
            count: 0,
            text_bytes: 0,
            rejected: false,
        }
    }

    fn indicator(&self) -> Indicator {
        if self.rejected {
            Indicator::Rejected
        } else if self.capture.is_some() {
            Indicator::Secret
        } else {
            Indicator::Ordinary
        }
    }

    fn cancel(&mut self) {
        self.rejected = true;
        self.capture = None;
        self.edit.parts.clear();
        self.ordinary.clear();
    }

    fn flush_text(&mut self) {
        if !self.ordinary.is_empty() {
            self.edit
                .parts
                .push(Part::Text(std::mem::take(&mut self.ordinary)));
        }
    }

    fn open(&mut self, command: bool) -> Result<(), Rejected> {
        if !self.available || self.count == MAX_VALUES {
            return Err(Rejected);
        }
        self.count += 1;
        let marker = if command { COMMAND } else { MARKER };
        let overlap = marker.len().saturating_sub(self.ordinary.len());
        self.edit.remove_before += overlap;
        self.text_bytes -= marker.len() - overlap;
        self.ordinary
            .truncate(self.ordinary.len().saturating_sub(marker.len()));
        self.flush_text();
        self.prefix = Prefix::default();
        self.pending.0.clear();
        self.capture = Some(if command {
            Capture::field()
        } else {
            Capture::literal()
        });
        Ok(())
    }

    /// May be called for either individual keys or fragments of the same
    /// paste. Text, including a pasted return, can never confirm a command.
    fn feed(&mut self, text: &str) -> Result<(), Rejected> {
        let result = self.scan(text);
        if result.is_err() {
            self.cancel();
        }
        result
    }

    fn scan(&mut self, mut text: &str) -> Result<(), Rejected> {
        if self.rejected
            || matches!(
                self.edit.parts.last(),
                Some(Part::Value(Syntax::Command, _))
            )
        {
            return Err(Rejected);
        }
        while let Some(ch) = text.chars().next() {
            if let Some(capture) = &mut self.capture {
                let Some(rest) = capture.feed(text)? else {
                    break;
                };
                self.seal()?;
                text = rest;
                continue;
            }
            if self.prefix.opens_literal(ch) {
                if self.prefix.command() || self.pending.opens(' ') {
                    // Ambiguous command and literal. Never leave an active slash.
                    return Err(Rejected);
                }
                self.open(false)?;
            } else if self.prefix.command() && Prefix::separator(ch) {
                if matches!(ch, '\r' | '\n') {
                    return Err(Rejected);
                }
                self.open(true)?;
            } else if ch.is_control() && !matches!(ch, '\t' | '\r' | '\n') {
                // Filtering a control could assemble a marker out of
                // previously separate text. Reject this transaction.
                return Err(Rejected);
            } else {
                self.pending.ordinary(ch)?;
                self.text_bytes += ch.len_utf8();
                if self.text_bytes > MAX_TEXT_BYTES {
                    return Err(Rejected);
                }
                self.prefix.ordinary(ch);
                self.ordinary.push(ch);
            }
            text = &text[ch.len_utf8()..];
        }
        Ok(())
    }

    fn seal(&mut self) -> Result<(), Rejected> {
        let mut capture = self.capture.take().ok_or(Rejected)?;
        capture.submit()?;
        self.edit
            .parts
            .push(Part::Value(capture.syntax, capture.value));
        Ok(())
    }

    fn return_key(&self) -> ReturnKey {
        if self.rejected {
            return ReturnKey::Reject;
        }
        match self.capture.as_ref().map(|c| c.mode) {
            None if self.prefix.command() => ReturnKey::OpenField,
            Some(Mode::Field) => ReturnKey::SealField,
            Some(Mode::Fence(_)) => ReturnKey::Newline,
            None => ReturnKey::Ordinary,
            _ => ReturnKey::Reject,
        }
    }

    /// Only a distinct key event invokes this. An ordinary return remains
    /// the caller's responsibility after a successful finish.
    fn enter(&mut self) -> Result<ReturnKey, Rejected> {
        let key = self.return_key();
        let result = match key {
            ReturnKey::OpenField => self.open(true),
            ReturnKey::SealField => self.seal(),
            ReturnKey::Newline => self.feed("\n"),
            ReturnKey::Ordinary => Ok(()),
            ReturnKey::Reject => Err(Rejected),
        };
        if result.is_err() {
            self.cancel();
        }
        result.map(|()| key)
    }

    /// Never route an edit to the ordinary composer while capturing.
    fn backspace(&mut self) -> bool {
        if let Some(capture) = &mut self.capture {
            capture.backspace();
            return true;
        }
        self.rejected
    }

    /// A marker newly joined to previously exposed text cannot turn those
    /// bytes into a private value. Reject the whole edit instead.
    fn finish(mut self, after: &str) -> Result<Edit, Rejected> {
        if self.rejected || self.capture.is_some() {
            return Err(Rejected);
        }
        self.prefix.check_join(after)?;
        self.flush_text();
        Ok(self.edit)
    }
}

#[cfg(test)]
mod tests;
