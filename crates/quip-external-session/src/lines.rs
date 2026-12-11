//! Splitting a transcript into JSONL lines with the reader limits, and the
//! types both readers share.
//!
//! Readers get the bytes a client consumed, which end at a newline unless a
//! file was handed over directly. A last line without a newline is still
//! offered, marked unterminated, so a reader can parse it when it is complete
//! and count it as a live writer's partial line when it is not.

use sha2::{Digest, Sha256};

/// Lines longer than this are skipped, never parsed.
pub const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;

/// A transcript with more lines than this is refused.
pub const MAX_LINES: usize = 1_000_000;

/// One line of a transcript.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Line<'a> {
    /// 1-based line number in the file.
    pub number: u32,
    /// Byte offset of the line's first byte.
    pub offset: usize,
    /// The line without its terminator (`\n` or `\r\n`).
    pub bytes: &'a [u8],
    /// Whether a newline followed the line.
    pub terminated: bool,
}

impl Line<'_> {
    /// Whether the line holds only whitespace.
    pub fn is_blank(&self) -> bool {
        self.bytes.iter().all(u8::is_ascii_whitespace)
    }
}

/// Iterates the lines of `bytes`, blank ones included.
pub fn split(bytes: &[u8]) -> impl Iterator<Item = Line<'_>> {
    let mut offset = 0;
    let mut number = 0_u32;
    std::iter::from_fn(move || {
        if offset >= bytes.len() {
            return None;
        }
        number = number.saturating_add(1);
        let rest = &bytes[offset..];
        let (line, terminated, consumed) = match rest.iter().position(|byte| *byte == b'\n') {
            Some(end) => (&rest[..end], true, end + 1),
            None => (rest, false, rest.len()),
        };
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let start = offset;
        offset += consumed;
        Some(Line {
            number,
            offset: start,
            bytes: line,
            terminated,
        })
    })
}

/// How many bytes of a file being written a reader should consume: up to and
/// including its last newline, so a live writer's partial line is left out.
pub fn snapshot_len(bytes: &[u8]) -> usize {
    bytes
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |end| end + 1)
}

/// Lowercase hex SHA-256 of a line's bytes, as the import ledger records it.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(64);
    for byte in digest {
        hex.push(char::from(b"0123456789abcdef"[usize::from(byte >> 4)]));
        hex.push(char::from(b"0123456789abcdef"[usize::from(byte & 15)]));
    }
    hex
}

/// Limits a reader applies while splitting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineLimits {
    pub max_line_bytes: usize,
    pub max_lines: usize,
}

impl Default for LineLimits {
    fn default() -> Self {
        Self {
            max_line_bytes: MAX_LINE_BYTES,
            max_lines: MAX_LINES,
        }
    }
}

/// Limits on what an import turns into Quip nodes. Older whole turns past
/// either limit are listed in the summary index instead (the materialization
/// window).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowLimits {
    /// Source entries. The legacy reader allows 250,000; an import keeps fewer
    /// so that the one transaction committing it stays short.
    pub max_entries: usize,
    /// Bytes of source lines, as the legacy reader allows.
    pub max_bytes: u64,
}

impl Default for WindowLimits {
    fn default() -> Self {
        Self {
            max_entries: 75_000,
            max_bytes: 64 * 1024 * 1024,
        }
    }
}

/// Picks the newest whole turns that fit `limits`. `turns` lists, oldest
/// first, each turn's entry count and byte size. Returns the index of the
/// first kept turn; the newest turn is always kept, even alone over a limit.
pub fn window_start(turns: &[(usize, u64)], limits: WindowLimits) -> usize {
    let mut entries = 0_usize;
    let mut bytes = 0_u64;
    for (index, (count, size)) in turns.iter().enumerate().rev() {
        let next_entries = entries.saturating_add(*count);
        let next_bytes = bytes.saturating_add(*size);
        if index + 1 < turns.len()
            && (next_entries > limits.max_entries || next_bytes > limits.max_bytes)
        {
            return index + 1;
        }
        entries = next_entries;
        bytes = next_bytes;
    }
    0
}

/// Index lines keep at most this many characters of a prompt.
pub const MAX_INDEX_CHARS: usize = 512;

/// One source line of a converted entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceLine {
    /// 1-based line number.
    pub number: u32,
    /// SHA-256 of the line's bytes, without the terminator.
    pub sha256: String,
}

impl SourceLine {
    /// The line's number and hash.
    pub fn of(line: &Line<'_>) -> Self {
        Self {
            number: line.number,
            sha256: sha256_hex(line.bytes),
        }
    }
}

/// A summary written when the source tool compacted its context.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PriorSummary {
    pub text: String,
    pub timestamp_ms: Option<i64>,
    pub line: SourceLine,
}

/// One prompt listed in the summary index instead of converted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexedPrompt {
    pub timestamp_ms: Option<i64>,
    /// The prompt on one line, at most [`MAX_INDEX_CHARS`] characters.
    pub text: String,
    /// Tool calls made in the turn the prompt opened.
    pub tool_calls: u32,
}

/// Why a transcript could not be read at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadError {
    /// More lines than [`LineLimits::max_lines`].
    TooManyLines { limit: usize },
}

impl std::fmt::Display for ReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooManyLines { limit } => {
                write!(f, "the transcript has more than {limit} lines")
            }
        }
    }
}

impl std::error::Error for ReadError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_snapshot_ends_at_the_last_newline() {
        assert_eq!(snapshot_len(b"a\nb\npartial"), 4);
        assert_eq!(snapshot_len(b"a\n"), 2);
        assert_eq!(snapshot_len(b"partial"), 0);
    }

    #[test]
    fn lines_keep_numbers_offsets_and_the_unterminated_tail() {
        let lines: Vec<_> = split(b"a\r\n\nbc\nd").collect();
        assert_eq!(lines.len(), 4);
        assert_eq!(
            (lines[0].number, lines[0].offset, lines[0].bytes),
            (1, 0, &b"a"[..])
        );
        assert!(lines[1].is_blank());
        assert_eq!((lines[2].number, lines[2].offset), (3, 4));
        assert!(lines[2].terminated);
        assert_eq!(lines[3].bytes, b"d");
        assert!(!lines[3].terminated);
        assert_eq!(split(b"").count(), 0);
        assert_eq!(split(b"x\n").count(), 1);
    }

    #[test]
    fn window_keeps_the_newest_whole_turns() {
        let limits = WindowLimits {
            max_entries: 10,
            max_bytes: 100,
        };
        assert_eq!(window_start(&[], limits), 0);
        assert_eq!(window_start(&[(4, 10), (4, 10), (4, 10)], limits), 1);
        assert_eq!(window_start(&[(1, 90), (1, 20)], limits), 1);
        // The newest turn stays even when it alone is over a limit.
        assert_eq!(window_start(&[(1, 1), (50, 1)], limits), 1);
        assert_eq!(window_start(&[(50, 1)], limits), 0);
        assert_eq!(window_start(&[(5, 50), (5, 50)], limits), 0);
    }

    #[test]
    fn line_digests_are_lowercase_hex() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
