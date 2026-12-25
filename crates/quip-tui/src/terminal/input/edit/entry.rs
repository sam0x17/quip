//! Keep frame ownership and editing together. Only this boundary handles
//! bytes borrowed from the terminal owner. A failed paste has no replay path.

mod display;
mod route;

pub(crate) use display::Feedback;
pub(super) use route::{Delivery, Owner, Target};

use super::{Edit, Indicator, Rejected, ReturnKey, Transaction};
use crate::terminal::input::paste::Paste;
use zeroize::Zeroize;

/// The terminal owner also wipes its fixed read allocation on drop. Clear
/// each consumed slice here, including every error and unwind path.
struct Read<'a>(&'a mut [u8]);

impl Drop for Read<'_> {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

#[derive(Debug, PartialEq, Eq)]
enum State {
    Pasting,
    Editing(Indicator),
    Blocked,
}

struct Entry {
    insertion: Transaction,
    paste: Option<Paste>,
}

impl Entry {
    fn new(before: &str, available: bool) -> Self {
        Self {
            insertion: Transaction::new(before, available),
            paste: None,
        }
    }

    fn state(&self) -> State {
        if self.paste.is_some() {
            State::Pasting
        } else if self.insertion.rejected {
            State::Blocked
        } else {
            State::Editing(self.insertion.indicator())
        }
    }

    fn cancel(&mut self) {
        self.insertion.cancel();
        if let Some(paste) = &mut self.paste {
            paste.cancel();
        }
    }

    /// A printable key in strict UTF-8, before making an editor event.
    fn typed(&mut self, bytes: &mut [u8]) {
        let key = Read(bytes);
        if self.paste.is_none()
            && let Ok(text) = std::str::from_utf8(key.0)
            && text
                .chars()
                .next()
                .is_some_and(|ch| !ch.is_control() && ch.len_utf8() == text.len())
        {
            let _ = self.insertion.feed(text);
            return;
        }
        self.cancel();
    }

    /// Called immediately after the terminal owner decodes an opening
    /// marker. From this point it must deliver raw bytes through the close.
    fn begin(&mut self, limit: usize) {
        if self.paste.is_some() {
            self.cancel();
            return;
        }
        let mut paste = Paste::new(limit);
        if self.insertion.rejected {
            paste.cancel();
        }
        self.paste = Some(paste);
    }

    /// Return remaining bytes only to the input router. A read boundary
    /// can land anywhere inside a second marker. Never drop part of it.
    /// The router inhibits confirmation until input drains and is redrawn.
    fn pasted<'a>(&mut self, bytes: &'a mut [u8]) -> &'a mut [u8] {
        let mut raw = Read(bytes);
        let Some(paste) = &mut self.paste else {
            self.cancel();
            return &mut [];
        };
        let Some(used) = paste.push(raw.0) else {
            return &mut [];
        };
        let frame = self.paste.take().expect("active frame");
        if frame
            .text()
            .and_then(|text| self.insertion.feed(text))
            .is_err()
        {
            self.cancel();
            return &mut [];
        }
        let (head, rest) = std::mem::take(&mut raw.0).split_at_mut(used);
        head.zeroize();
        rest
    }

    fn enter(&mut self) -> Result<ReturnKey, Rejected> {
        if self.paste.is_some() {
            self.cancel();
            return Err(Rejected);
        }
        self.insertion.enter()
    }

    fn backspace(&mut self) -> bool {
        if self.paste.is_some() {
            self.cancel();
            return true;
        }
        self.insertion.backspace()
    }

    fn finish(self, after: &str) -> Result<Edit, Rejected> {
        if self.paste.is_some() {
            return Err(Rejected);
        }
        self.insertion.finish(after)
    }
}

#[cfg(test)]
mod tests;
