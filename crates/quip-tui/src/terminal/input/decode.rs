//! Incremental terminal framing. Escapes, ordinary scalars and the paste
//! opener must have one owner across read boundaries. The consumer handles
//! a paste body before calling the decoder for the next key.

use super::{Rejected, escape, paste::OPEN};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use zeroize::{Zeroize, Zeroizing};

const ESC: u8 = 27;
const MAX_SEQUENCE: usize = 128;

pub(super) enum Decoded {
    Event(Event),
    Paste,
}

pub(super) struct Decoder {
    scratch: Zeroizing<[u8; MAX_SEQUENCE]>,
    len: usize,
    // After a standalone Escape, a delayed paste opener must never let a
    // paste turn into ordinary key events, even after a UI transition.
    late: Option<usize>,
    // A disproved opener releases only the known, public punctuation.
    // Its first mismatching byte stays with the reader until then.
    ordinary: &'static [u8],
    rejected: bool,
}

impl Decoder {
    pub(super) fn new() -> Self {
        Self {
            scratch: Zeroizing::new([0; MAX_SEQUENCE]),
            len: 0,
            late: None,
            ordinary: &[],
            rejected: false,
        }
    }

    pub(super) fn pending(&self) -> bool {
        self.len != 0 || self.late.is_some() || self.rejected || !self.ordinary.is_empty()
    }

    /// An expired Escape has already reached its destination. Keep the
    /// late-opener check across a menu change. Only a real continuation
    /// or other unfinished input must pin the old destination.
    pub(super) fn can_retarget(&self) -> bool {
        self.len == 0
            && !self.rejected
            && self.ordinary.is_empty()
            && matches!(self.late, None | Some(1))
    }

    pub(super) fn escape_pending(&self) -> bool {
        self.len == 1 && self.scratch[0] == ESC
    }

    /// Resolve only an unadorned Escape. No deadline ever closes a paste,
    /// a partial UTF-8 scalar, a parameter sequence or an active secret.
    pub(super) fn expire_escape(&mut self) -> Option<Decoded> {
        if !self.escape_pending() {
            return None;
        }
        self.clear();
        self.late = Some(1);
        Some(key(KeyCode::Esc, KeyModifiers::NONE))
    }

    fn clear(&mut self) {
        self.scratch[..self.len].zeroize();
        self.len = 0;
    }

    pub(super) fn cancel(&mut self) {
        self.clear();
        self.late = None;
        self.ordinary = &[];
        self.rejected = true;
    }

    /// Consume just enough of the read to produce a single event. The
    /// returned count includes bytes consumed when a sequence is incomplete.
    /// A previously held public character can be delivered with count zero.
    pub(super) fn take(&mut self, bytes: &mut [u8]) -> Result<(usize, Option<Decoded>), Rejected> {
        for (i, b) in bytes.iter_mut().enumerate() {
            if let Some(n) = self.late.take() {
                if *b == OPEN[n] {
                    b.zeroize();
                    if n + 1 == OPEN.len() {
                        self.cancel();
                        bytes.zeroize();
                        return Err(Rejected);
                    }
                    self.late = Some(n + 1);
                    continue;
                }
                self.ordinary = &OPEN[1..n];
            }
            if let Some((&ch, rest)) = self.ordinary.split_first() {
                self.ordinary = rest;
                return Ok((
                    i,
                    Some(key(KeyCode::Char(char::from(ch)), KeyModifiers::NONE)),
                ));
            }
            let next = self.advance(*b);
            b.zeroize();
            match next {
                Ok(None) => {}
                Ok(Some(item)) => return Ok((i + 1, Some(item))),
                Err(Rejected) => {
                    self.cancel();
                    bytes.zeroize();
                    return Err(Rejected);
                }
            }
        }
        Ok((bytes.len(), None))
    }

    fn advance(&mut self, b: u8) -> Result<Option<Decoded>, Rejected> {
        if self.rejected || self.len == MAX_SEQUENCE {
            return Err(Rejected);
        }
        self.scratch[self.len] = b;
        self.len += 1;
        let data = &self.scratch[..self.len];
        let item = match data {
            [ESC] | [ESC, b'[' | b'O'] => return Ok(None),
            [ESC, ESC] => {
                // The second Escape may start a new paste.
                self.scratch[1].zeroize();
                self.len = 1;
                return Ok(Some(key(KeyCode::Esc, KeyModifiers::NONE)));
            }
            [ESC, b'[' | b'O', ..] => {
                if data == OPEN {
                    Decoded::Paste
                } else {
                    if !complete(&data[1..])? {
                        return Ok(None);
                    }
                    Decoded::Event(escape::decode(&data[1..])?)
                }
            }
            _ => {
                let alt = data[0] == ESC;
                let Some(mut event) = scalar(&data[usize::from(alt)..])? else {
                    return Ok(None);
                };
                if alt {
                    event.modifiers |= KeyModifiers::ALT;
                }
                Decoded::Event(Event::Key(event))
            }
        };
        self.clear();
        Ok(Some(item))
    }
}

/// An X10 mouse frame starts with a final character and then three raw
/// bytes. Linux console function keys may have a second opening bracket.
fn complete(body: &[u8]) -> Result<bool, Rejected> {
    if body.starts_with(b"[M") {
        return Ok(body.len() == 5);
    }
    if body == b"[[" {
        return Ok(false);
    }
    match body.last() {
        Some(0x40..=0x7e) => Ok(true),
        Some(0x20..=0x3f) => Ok(false),
        _ => Err(Rejected),
    }
}

fn key(code: KeyCode, modifiers: KeyModifiers) -> Decoded {
    Decoded::Event(Event::Key(KeyEvent::new(code, modifiers)))
}

/// Raw mode distinguishes Ctrl+J from a carriage return.
fn scalar(bytes: &[u8]) -> Result<Option<KeyEvent>, Rejected> {
    let mut modifiers = KeyModifiers::NONE;
    let code = match bytes {
        [b'\r'] => KeyCode::Enter,
        [b'\t'] => KeyCode::Tab,
        [127] => KeyCode::Backspace,
        [b @ (0..=26 | 28..=31)] => {
            modifiers = KeyModifiers::CONTROL;
            KeyCode::Char(match b {
                0 => ' ',
                1..=26 => char::from(*b - 1 + b'a'),
                _ => char::from(*b - 28 + b'4'),
            })
        }
        _ => {
            let s = match std::str::from_utf8(bytes) {
                Ok(s) => s,
                Err(e) if e.error_len().is_none() => return Ok(None),
                Err(_) => return Err(Rejected),
            };
            let ch = s.chars().next().ok_or(Rejected)?;
            if ch.is_control() || s.len() != ch.len_utf8() {
                return Err(Rejected);
            }
            if ch.is_uppercase() {
                modifiers = KeyModifiers::SHIFT;
            }
            KeyCode::Char(ch)
        }
    };
    Ok(Some(KeyEvent::new(code, modifiers)))
}

#[cfg(test)]
mod tests;
