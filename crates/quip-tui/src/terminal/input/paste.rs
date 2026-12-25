//! Frame one bracketed paste after its opening marker. The reader owns the
//! original read buffer and must quarantine any typeahead after rejection.

use super::Rejected;
use zeroize::Zeroizing;

const MAX_BYTES: usize = 16 * 1024 * 1024;
pub(super) const OPEN: &[u8] = b"\x1b[200~";
pub(super) const CLOSE: &[u8] = b"\x1b[201~";

pub(super) struct Paste {
    storage: Option<Zeroizing<Box<[u8]>>>,
    used: usize,
    validated: usize,
    // A possible delimiter is represented by a slice of a static marker.
    // It costs no payload space, even at the exact byte limit.
    prefix: &'static [u8],
    depth: usize,
}

impl Paste {
    pub(super) fn new(limit: usize) -> Self {
        Self {
            storage: Some(Zeroizing::new(
                vec![0; limit.min(MAX_BYTES)].into_boxed_slice(),
            )),
            used: 0,
            validated: 0,
            prefix: &[],
            depth: 1,
        }
    }

    /// Drop and wipe the payload immediately. Keep matching delimiters so
    /// cancelling halfway through one cannot release the rest as keystrokes.
    pub(super) fn cancel(&mut self) {
        self.storage = None;
        self.used = 0;
        self.validated = 0;
    }

    /// None consumes the whole chunk. Some counts bytes through the outer
    /// closing marker in this chunk, or zero if already complete.
    pub(super) fn push(&mut self, input: &[u8]) -> Option<usize> {
        if self.depth == 0 {
            return Some(0);
        }
        let mut rest = input;
        while let Some(first) = rest.first() {
            if self.prefix.is_empty() && *first != OPEN[0] {
                let end = rest
                    .iter()
                    .position(|&b| b == OPEN[0])
                    .unwrap_or(rest.len());
                self.append(&rest[..end]);
                rest = &rest[end..];
                continue;
            }

            let index = self.prefix.len();
            let Some(marker) = [OPEN, CLOSE]
                .into_iter()
                .find(|marker| marker.starts_with(self.prefix) && marker.get(index) == Some(first))
            else {
                // The current byte may itself be the start of a delimiter.
                self.append(self.prefix);
                self.prefix = &[];
                continue;
            };
            rest = &rest[1..];
            if index + 1 < marker.len() {
                self.prefix = &marker[..index + 1];
                continue;
            }
            self.prefix = &[];
            if marker == OPEN {
                // Nested pastes are ambiguous. Discard through every
                // corresponding close. Saturation means discard forever.
                self.cancel();
                self.depth = self.depth.saturating_add(1);
            } else if self.depth != usize::MAX {
                self.depth -= 1;
                if self.depth == 0 {
                    break;
                }
            }
        }
        self.validate();
        (self.depth == 0).then_some(input.len() - rest.len())
    }

    fn append(&mut self, bytes: &[u8]) {
        let Some(storage) = &mut self.storage else {
            return;
        };
        if bytes.len() > storage.len() - self.used {
            self.cancel();
            return;
        }
        let end = self.used + bytes.len();
        storage[self.used..end].copy_from_slice(bytes);
        self.used = end;
    }

    fn validate(&mut self) {
        let Some(storage) = &self.storage else {
            return;
        };
        match std::str::from_utf8(&storage[self.validated..self.used]) {
            Ok(_) => self.validated = self.used,
            // Only an unfinished scalar may carry into the next read.
            Err(error) if self.depth != 0 && error.error_len().is_none() => {
                self.validated += error.valid_up_to();
            }
            Err(_) => self.cancel(),
        }
    }

    pub(super) fn text(&self) -> Result<&str, Rejected> {
        if self.depth != 0 {
            return Err(Rejected);
        }
        let storage = self.storage.as_ref().ok_or(Rejected)?;
        std::str::from_utf8(&storage[..self.used]).map_err(|_| Rejected)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each sample ends in the outer closing marker followed by typeahead.
    fn all_cuts(sample: &[u8], limit: usize, expected: Option<&str>) {
        let end = sample.len() - b"tail".len();
        for first in 0..end {
            for second in first..end {
                let mut paste = Paste::new(limit);
                for part in [&sample[..first], &sample[first..second]] {
                    assert!(paste.push(part).is_none());
                    assert!(paste.text().is_err());
                }
                assert!(paste.push(&sample[second..]) == Some(end - second));
                assert!(paste.text().ok() == expected);
                assert!(paste.push(b"more\x1b[201~") == Some(0));
                assert!(paste.text().ok() == expected);
            }
        }
    }

    #[test]
    fn preserves_unicode_controls_and_false_prefixes_at_the_exact_limit() {
        let sample = "\r\né界🦀\u{fffd}\0\x1b\x1b[2x\x1b[200X\x1b[201\x1b[201~tail";
        let text = sample.strip_suffix("\x1b[201~tail").unwrap();
        all_cuts(sample.as_bytes(), text.len(), Some(text));
        all_cuts(sample.as_bytes(), text.len() - 1, None);
        all_cuts(b"\x1b[201~tail", 0, Some(""));
        all_cuts(b"x\x1b[201~tail", 0, None);
    }

    #[test]
    fn invalid_and_incomplete_utf8_never_yield_text() {
        all_cuts(b"a\xffb\x1b[201~tail", 3, None);
        all_cuts(b"\xed\xa0\x80\x1b[201~tail", 3, None);
        all_cuts(b"a\xf0\x90\x80\x1b[201~tail", 4, None);
        let mut paste = Paste::new(3);
        assert!(paste.push(b"a\xff").is_none());
        assert!(paste.storage.is_none());
    }

    #[test]
    fn nested_frames_drain_through_the_outer_close_even_after_overflow() {
        let sample = b"abc\x1b[200~x\x1b[200~y\x1b[201~z\x1b[201~rest\x1b[201~tail";
        all_cuts(sample, sample.len(), None);
        all_cuts(sample, 2, None);
    }

    #[test]
    fn cancelling_inside_either_marker_preserves_drain_state() {
        for sample in [
            b"abc\x1b[201~".as_slice(),
            b"abc\x1b[200~x\x1b[201~rest\x1b[201~",
        ] {
            for cut in 0..sample.len() {
                let mut paste = Paste::new(sample.len());
                assert!(paste.push(&sample[..cut]).is_none());
                paste.cancel();
                assert!(paste.storage.is_none());
                for byte in &sample[cut..sample.len() - 1] {
                    assert!(paste.push(std::slice::from_ref(byte)).is_none());
                }
                assert!(paste.push(b"~tail") == Some(1));
                assert!(paste.text().is_err());
            }
        }
    }

    #[test]
    fn storage_is_bounded_and_released_on_rejection_or_cancellation() {
        let mut paste = Paste::new(usize::MAX);
        assert!(paste.storage.as_ref().is_some_and(|s| s.len() == MAX_BYTES));
        assert!(paste.push(b"x\x1b[201~") == Some(7));
        paste.cancel();
        assert!(paste.storage.is_none());
        assert!(paste.text().is_err());

        let mut paste = Paste::new(1);
        assert!(paste.push(b"xy").is_none());
        assert!(paste.storage.is_none());
        assert!(paste.push(CLOSE) == Some(CLOSE.len()));
        assert!(paste.text().is_err());
    }
}
