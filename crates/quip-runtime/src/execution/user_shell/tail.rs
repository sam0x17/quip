//! The newest output of a running `!` command, decoded as it arrives, so a
//! client can take exact deltas from successive snapshots.

/// At most this many decoded bytes are kept.
pub(super) const TAIL_BYTES: usize = 16 * 1024;

/// A command's output decoded as UTF-8 read by read. Invalid bytes become
/// U+FFFD as `String::from_utf8_lossy` writes them for the whole output, and
/// a character split across reads waits for its remaining bytes, so every
/// snapshot continues the same text. The front is dropped on character
/// boundaries to keep at most [`TAIL_BYTES`].
#[derive(Debug, Default)]
pub(super) struct OutputTail {
    text: String,
    /// Decoded bytes dropped from the front of `text`.
    dropped: u64,
    /// Raw bytes read.
    read: u64,
    /// The start of a character whose remaining bytes have not arrived: at
    /// most 3 bytes.
    incomplete: Vec<u8>,
}

impl OutputTail {
    pub(super) fn push(&mut self, bytes: &[u8]) {
        self.read += bytes.len() as u64;
        let joined;
        let input = if self.incomplete.is_empty() {
            bytes
        } else {
            let mut start = std::mem::take(&mut self.incomplete);
            start.extend_from_slice(bytes);
            joined = start;
            &joined[..]
        };
        // Decode the whole read before keeping its tail, so the front is
        // trimmed once per read rather than once per replaced byte.
        let mut decoded = String::new();
        let mut chunks = input.utf8_chunks().peekable();
        while let Some(chunk) = chunks.next() {
            decoded.push_str(chunk.valid());
            let invalid = chunk.invalid();
            if invalid.is_empty() {
                continue;
            }
            let cut_short = chunks.peek().is_none()
                && std::str::from_utf8(invalid).is_err_and(|error| error.error_len().is_none());
            if cut_short {
                self.incomplete = invalid.to_vec();
            } else {
                decoded.push(char::REPLACEMENT_CHARACTER);
            }
        }
        self.append(&decoded);
    }

    /// The kept text and the decoded bytes dropped before it.
    pub(super) fn snapshot(&self) -> (String, u64) {
        (self.text.clone(), self.dropped)
    }

    /// The raw bytes the decoded text came from: every byte read but the
    /// start of a character still arriving. A client continuing from the
    /// raw output starts there, wherever invalid bytes were replaced.
    pub(super) fn raw_end(&self) -> u64 {
        self.read - self.incomplete.len() as u64
    }

    fn append(&mut self, text: &str) {
        if text.len() >= TAIL_BYTES {
            let start = boundary_from(text, text.len() - TAIL_BYTES);
            self.dropped += (self.text.len() + start) as u64;
            self.text.clear();
            self.text.push_str(&text[start..]);
            return;
        }
        self.text.push_str(text);
        let excess = self.text.len().saturating_sub(TAIL_BYTES);
        if excess > 0 {
            let start = boundary_from(&self.text, excess);
            self.text.drain(..start);
            self.dropped += start as u64;
        }
    }
}

/// The first character boundary of `text` at or after `index`.
fn boundary_from(text: &str, index: usize) -> usize {
    (index..=text.len())
        .find(|&at| text.is_char_boundary(at))
        .unwrap_or(text.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Takes from a snapshot only what follows the text a client already
    /// has, as a client taking deltas does. A snapshot that starts past the
    /// text leaves a gap, filled here with `?` so offsets still line up.
    /// Returns whether it did.
    fn take_delta(text: &mut String, output: &str, offset: u64) -> bool {
        let offset = offset as usize;
        let gap = text.len() < offset;
        if gap {
            text.extend(std::iter::repeat_n('?', offset - text.len()));
        }
        if offset + output.len() > text.len() {
            text.push_str(&output[text.len() - offset..]);
        }
        gap
    }

    /// Feeds `bytes` in reads of the given sizes, repeating the last size,
    /// and checks each snapshot against a lossy decode of the whole output.
    /// Returns the text rebuilt from the snapshots' deltas and whether any
    /// snapshot left a gap.
    fn check(bytes: &[u8], sizes: &[usize]) -> (String, bool) {
        let whole = String::from_utf8_lossy(bytes).into_owned();
        let mut tail = OutputTail::default();
        let (mut rebuilt, mut gap) = (String::new(), false);
        let mut rest = bytes;
        let mut sizes = sizes.iter().copied();
        let mut size = 1;
        while !rest.is_empty() {
            size = sizes.next().unwrap_or(size).max(1);
            let (read, after) = rest.split_at(size.min(rest.len()));
            rest = after;
            tail.push(read);
            let (output, offset) = tail.snapshot();
            assert!(output.len() <= TAIL_BYTES);
            let start = offset as usize;
            assert_eq!(
                whole.get(start..start + output.len()),
                Some(output.as_str()),
                "a snapshot covers its range of the lossily decoded output"
            );
            gap |= take_delta(&mut rebuilt, &output, offset);
        }
        assert_eq!(rebuilt.len(), whole.len());
        if !gap {
            assert_eq!(rebuilt, whole);
        }
        (rebuilt, gap)
    }

    #[test]
    fn a_character_split_across_reads_waits_for_its_last_byte() {
        let mut tail = OutputTail::default();
        tail.push(b"price: \xe2\x82");
        assert_eq!(tail.snapshot(), ("price: ".into(), 0));
        tail.push(b"\xac 5\n");
        assert_eq!(tail.snapshot(), ("price: \u{20ac} 5\n".into(), 0));
        // A four-byte character arriving one byte at a time.
        let bytes = "\u{1f600}".as_bytes();
        for byte in &bytes[..3] {
            tail.push(&[*byte]);
            assert_eq!(tail.snapshot().0, "price: \u{20ac} 5\n");
        }
        tail.push(&bytes[3..]);
        assert_eq!(tail.snapshot().0, "price: \u{20ac} 5\n\u{1f600}");
    }

    #[test]
    fn invalid_bytes_become_replacement_characters_as_a_lossy_decode_of_the_whole() {
        let mut tail = OutputTail::default();
        tail.push(b"a\xffb\xe2\x82");
        assert_eq!(tail.snapshot().0, "a\u{fffd}b");
        // The held bytes start no character after all.
        tail.push(b"c");
        assert_eq!(tail.snapshot().0, "a\u{fffd}b\u{fffd}c");
        tail.push(b"\xc0\x80\xed\xa0\x80d");
        assert_eq!(
            tail.snapshot().0,
            String::from_utf8_lossy(b"a\xffb\xe2\x82c\xc0\x80\xed\xa0\x80d")
        );
    }

    #[test]
    fn the_raw_end_counts_the_bytes_decoded_so_far() {
        let mut tail = OutputTail::default();
        // A U+FFFD the command printed is three raw bytes, as decoded.
        tail.push("a\u{fffd}b".as_bytes());
        assert_eq!((tail.snapshot().0.len(), tail.raw_end()), (5, 5));
        // A replaced byte is one raw byte and three decoded; the start of a
        // character still arriving is neither yet.
        tail.push(b"\xff\xe2\x82");
        assert_eq!((tail.snapshot().0.len(), tail.raw_end()), (8, 6));
        tail.push(b"\xac");
        assert_eq!((tail.snapshot().0.len(), tail.raw_end()), (11, 9));
        // Dropping the front changes neither end.
        tail.push(&[b'x'; TAIL_BYTES]);
        let (text, dropped) = tail.snapshot();
        assert_eq!(dropped as usize + text.len(), 11 + TAIL_BYTES);
        assert_eq!(tail.raw_end(), 9 + TAIL_BYTES as u64);
    }

    #[test]
    fn the_front_drops_on_character_boundaries_and_counts_decoded_bytes() {
        let mut tail = OutputTail::default();
        tail.push("\u{e9}".repeat(TAIL_BYTES / 2).as_bytes());
        assert_eq!(tail.snapshot().1, 0);
        // One more byte drops a whole two-byte character, not half of one.
        tail.push(b"x");
        let (text, dropped) = tail.snapshot();
        assert_eq!((text.len(), dropped), (TAIL_BYTES - 1, 2));
        tail.push("\u{20ac}".as_bytes());
        let (text, dropped) = tail.snapshot();
        assert_eq!((text.len(), dropped), (TAIL_BYTES, 4));
        assert!(text.starts_with('\u{e9}') && text.ends_with("x\u{20ac}"));
        // A read longer than the tail keeps only its own end.
        let long = "\u{20ac}".repeat(TAIL_BYTES);
        tail.push(long.as_bytes());
        let (text, dropped) = tail.snapshot();
        assert_eq!(text.len(), TAIL_BYTES - 1);
        assert_eq!(dropped as usize + text.len(), TAIL_BYTES + 4 + long.len());
        // A replacement character counts as its 3 decoded bytes.
        let mut tail = OutputTail::default();
        tail.push(&[0xff; TAIL_BYTES]);
        let (text, dropped) = tail.snapshot();
        assert_eq!(dropped as usize + text.len(), 3 * TAIL_BYTES);
        assert!(text.chars().all(|c| c == char::REPLACEMENT_CHARACTER));
    }

    #[test]
    fn deltas_from_every_snapshot_rebuild_the_lossy_output_exactly() {
        let mut bytes = Vec::new();
        for line in 0..1200 {
            let text =
                format!("{line}: caf\u{e9} \u{20ac} \u{1f600} r\u{e9}sum\u{e9} \u{65e5}\u{672c}");
            bytes.extend_from_slice(text.as_bytes());
            if line % 7 == 0 {
                bytes.extend_from_slice(b" \xff\xe2\x82 \xf0\x9f");
            }
            bytes.push(b'\n');
        }
        assert!(bytes.len() > 2 * TAIL_BYTES);
        for sizes in [&[1][..], &[2], &[3], &[5, 1, 7], &[8192], &[4096, 3, 9000]] {
            assert!(!check(&bytes, sizes).1, "reads of {sizes:?} leave no gap");
        }
    }

    #[test]
    fn a_snapshot_after_a_gap_still_starts_on_a_character() {
        let bytes = "\u{1f600}".repeat(TAIL_BYTES);
        let mut tail = OutputTail::default();
        // Three tails' worth of decoded bytes in one read, then a fourth.
        tail.push(&bytes.as_bytes()[..3 * TAIL_BYTES - 2]);
        let (text, offset) = tail.snapshot();
        assert!(offset > 0);
        assert!(text.chars().all(|c| c == '\u{1f600}'));
        let mut rebuilt = String::new();
        assert!(take_delta(&mut rebuilt, &text, offset));
        let (rebuilt, gap) = check(bytes.as_bytes(), &[3 * TAIL_BYTES - 2, 1]);
        assert!(gap);
        assert!(rebuilt.ends_with(&"\u{1f600}".repeat(TAIL_BYTES / 4)));
    }
}
