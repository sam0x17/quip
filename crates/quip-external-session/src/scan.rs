//! Bounded head and tail reads of JSONL files.
//!
//! Listing never reads a whole transcript. It reads the first and last 64 KiB
//! and keeps only complete lines: a line cut by a window edge is counted as
//! truncated, and a last line without a newline (a live writer mid-append) is
//! counted as partial. Neither is parsed.

use rustix::fs::{Mode, OFlags};
use std::{
    fs::{File, Metadata},
    io,
    os::unix::fs::FileExt,
    path::Path,
    time::UNIX_EPOCH,
};

pub const HEAD_BYTES: usize = 64 * 1024;
pub const TAIL_BYTES: usize = 64 * 1024;

/// The first read of [`read_first_line`]; each further read doubles.
pub const FIRST_LINE_CHUNK: usize = 32 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScanLimits {
    pub head: usize,
    pub tail: usize,
    /// When the head window holds no newline, keep reading up to this many
    /// bytes to finish the first line. Codex's first line carries the session
    /// metadata and can exceed the head window.
    pub first_line: usize,
}

impl Default for ScanLimits {
    fn default() -> Self {
        Self {
            head: HEAD_BYTES,
            tail: TAIL_BYTES,
            first_line: HEAD_BYTES,
        }
    }
}

/// What a scan skipped.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScanStats {
    /// Lines cut by a window edge.
    pub truncated: u32,
    /// The file ended without a newline; that last line was ignored.
    pub partial_tail: bool,
    /// The whole file fit in the windows.
    pub complete: bool,
}

/// The complete lines of a file's head and tail. When the file fits in both
/// windows, every line is in `head` and `tail` is empty.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Scanned {
    pub size: u64,
    pub modified_ms: u64,
    pub head: Vec<Vec<u8>>,
    pub tail: Vec<Vec<u8>>,
    pub stats: ScanStats,
}

/// Opens a regular file without following a final symlink and without
/// blocking on a FIFO, and returns it with its metadata.
pub fn open_regular(path: &Path) -> io::Result<(File, Metadata)> {
    let fd = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    )?;
    let file = File::from(fd);
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    Ok((file, metadata))
}

/// Milliseconds since the Unix epoch of a file's modification time.
pub fn modified_ms(metadata: &Metadata) -> u64 {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

/// Reads the complete lines of `path`'s head and tail windows.
pub fn scan_file(path: &Path, limits: ScanLimits) -> io::Result<Scanned> {
    let (file, metadata) = open_regular(path)?;
    scan_open(&file, metadata.len(), modified_ms(&metadata), limits)
}

/// Scans an open file as `size` bytes long, the length when it was opened.
/// Every read stays inside `size`, so bytes a live writer appends meanwhile
/// are never read and cannot push a window past the end.
fn scan_open(file: &File, size: u64, modified_ms: u64, limits: ScanLimits) -> io::Result<Scanned> {
    let mut scanned = Scanned {
        size,
        modified_ms,
        ..Scanned::default()
    };
    let windows = limits.head as u64 + limits.tail as u64;
    if size <= windows {
        let bytes = read_at(file, 0, size as usize)?;
        scanned.stats.complete = true;
        scanned.head = head_lines(&bytes, true, &mut scanned.stats)
            .into_iter()
            .map(<[u8]>::to_vec)
            .collect();
        return Ok(scanned);
    }
    let mut head = read_at(file, 0, limits.head)?;
    if !head.contains(&b'\n') && limits.first_line > limits.head {
        let room = size.saturating_sub(head.len() as u64);
        let extra = usize::try_from(room).map_or(limits.first_line - limits.head, |room| {
            room.min(limits.first_line - limits.head)
        });
        let more = read_at(file, head.len() as u64, extra)?;
        let end = more
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(more.len(), |at| at + 1);
        head.extend_from_slice(&more[..end]);
    }
    scanned.head = head_lines(&head, false, &mut scanned.stats)
        .into_iter()
        .map(<[u8]>::to_vec)
        .collect();
    let start = size
        .saturating_sub(limits.tail as u64)
        .max(head.len() as u64)
        .min(size);
    let tail = read_at(file, start, (size - start) as usize)?;
    scanned.tail = tail_lines(
        &tail,
        start == head.len() as u64 && head.ends_with(b"\n"),
        &mut scanned.stats,
    )
    .into_iter()
    .map(<[u8]>::to_vec)
    .collect();
    Ok(scanned)
}

/// The first non-blank line of `path`, read in doubling chunks from
/// [`FIRST_LINE_CHUNK`] until its newline, at most `max` bytes in all. `None`
/// when no newline comes within `max` bytes or before the end, as when a
/// writer is still appending the line.
pub fn read_first_line(path: &Path, max: usize) -> io::Result<Option<Vec<u8>>> {
    let (file, metadata) = open_regular(path)?;
    first_line_of(&file, metadata.len(), max)
}

/// [`read_first_line`] over an open file of `size` bytes.
fn first_line_of(file: &File, size: u64, max: usize) -> io::Result<Option<Vec<u8>>> {
    let limit = usize::try_from(size).map_or(max, |size| size.min(max));
    let mut buffer = Vec::new();
    let mut line_start = 0;
    let mut chunk = FIRST_LINE_CHUNK;
    while buffer.len() < limit {
        let mut searched = buffer.len();
        let more = read_at(file, buffer.len() as u64, chunk.min(limit - buffer.len()))?;
        if more.is_empty() {
            break;
        }
        buffer.extend_from_slice(&more);
        while let Some(at) = buffer[searched..].iter().position(|byte| *byte == b'\n') {
            let end = searched + at;
            let line = trim_cr(&buffer[line_start..end]);
            if !line.is_empty() {
                return Ok(Some(line.to_vec()));
            }
            line_start = end + 1;
            searched = line_start;
        }
        chunk = chunk.saturating_mul(2);
    }
    Ok(None)
}

fn read_at(file: &File, offset: u64, length: usize) -> io::Result<Vec<u8>> {
    let mut buffer = vec![0; length];
    let mut filled = 0;
    while filled < length {
        match file.read_at(&mut buffer[filled..], offset + filled as u64) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    buffer.truncate(filled);
    Ok(buffer)
}

/// The complete, non-blank lines of a buffer read from the start of a file.
/// The last segment without a newline is partial when `at_eof`, else cut by
/// the window.
pub fn head_lines<'a>(buffer: &'a [u8], at_eof: bool, stats: &mut ScanStats) -> Vec<&'a [u8]> {
    let mut lines: Vec<&[u8]> = buffer.split(|byte| *byte == b'\n').collect();
    let last = lines.pop().unwrap_or_default();
    if !last.is_empty() {
        if at_eof {
            stats.partial_tail = true;
        } else {
            stats.truncated += 1;
        }
    }
    lines
        .into_iter()
        .map(trim_cr)
        .filter(|line| !line.is_empty())
        .collect()
}

/// The complete, non-blank lines of a buffer read up to the end of a file.
/// Unless `at_line_start`, the first segment began before the window and is
/// dropped as truncated. A last segment without a newline is partial. An
/// empty window has no lines and cuts none.
pub fn tail_lines<'a>(
    buffer: &'a [u8],
    at_line_start: bool,
    stats: &mut ScanStats,
) -> Vec<&'a [u8]> {
    let body = if at_line_start || buffer.is_empty() {
        buffer
    } else {
        match buffer.iter().position(|byte| *byte == b'\n') {
            Some(at) => {
                stats.truncated += 1;
                &buffer[at + 1..]
            }
            None => {
                stats.truncated += 1;
                return Vec::new();
            }
        }
    };
    head_lines(body, true, stats)
}

fn trim_cr(line: &[u8]) -> &[u8] {
    line.strip_suffix(b"\r").unwrap_or(line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn head_windows_drop_cut_and_partial_lines() {
        let mut stats = ScanStats::default();
        assert_eq!(
            head_lines(b"a\n\nb\r\ncut", false, &mut stats),
            [b"a" as &[u8], b"b"]
        );
        assert_eq!((stats.truncated, stats.partial_tail), (1, false));
        let mut stats = ScanStats::default();
        assert_eq!(head_lines(b"a\npartial", true, &mut stats), [b"a" as &[u8]]);
        assert!(stats.partial_tail);
        let mut stats = ScanStats::default();
        assert!(head_lines(b"", true, &mut stats).is_empty());
        assert_eq!(stats, ScanStats::default());
    }

    #[test]
    fn a_writer_appending_after_open_never_moves_a_window_past_the_size() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("growing.jsonl");
        // Opened at 65 KiB, still without a newline; the writer then reached
        // 70 KiB before the first line was extended.
        let stale = 65 * 1024;
        std::fs::write(&path, vec![b'x'; 70 * 1024]).unwrap();
        let file = File::open(&path).unwrap();
        let limits = ScanLimits {
            head: HEAD_BYTES,
            tail: 0,
            first_line: 1024 * 1024,
        };
        let scanned = scan_open(&file, stale, 0, limits).unwrap();
        assert_eq!(scanned.size, stale);
        assert!(scanned.head.is_empty() && scanned.tail.is_empty());
        assert_eq!(scanned.stats.truncated, 1);

        // With a tail window too, and a newline only past the stale size.
        let mut bytes = vec![b'x'; 70 * 1024];
        bytes.extend_from_slice(b"\n{}\n");
        std::fs::write(&path, &bytes).unwrap();
        let file = File::open(&path).unwrap();
        let limits = ScanLimits {
            head: 16 * 1024,
            tail: 16 * 1024,
            first_line: 1024 * 1024,
        };
        let scanned = scan_open(&file, stale, 0, limits).unwrap();
        assert!(scanned.head.is_empty() && scanned.tail.is_empty());
    }

    #[test]
    fn first_lines_are_read_in_chunks_up_to_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("first.jsonl");
        let read = |bytes: &[u8], max: usize| {
            std::fs::write(&path, bytes).unwrap();
            read_first_line(&path, max).unwrap()
        };
        assert_eq!(
            read(b"\n\r\n{\"a\":1}\r\nnext\n", 1024),
            Some(b"{\"a\":1}".to_vec())
        );
        // A line several chunks long is returned whole.
        let mut long = vec![b'x'; 5 * FIRST_LINE_CHUNK + 7];
        long.extend_from_slice(b"\nnext\n");
        assert_eq!(
            read(&long, 1024 * 1024).map(|line| line.len()),
            Some(5 * FIRST_LINE_CHUNK + 7)
        );
        // Longer than the limit, or not finished yet.
        assert_eq!(read(&long, 4 * FIRST_LINE_CHUNK), None);
        assert_eq!(read(b"{\"being\":\"written", 1024), None);
        assert_eq!(read(b"", 1024), None);

        // Bytes appended after the size was taken are not read.
        std::fs::write(&path, b"abc\n").unwrap();
        let file = File::open(&path).unwrap();
        assert_eq!(first_line_of(&file, 2, 1024).unwrap(), None);
    }

    #[test]
    fn tail_windows_drop_the_leading_fragment() {
        let mut stats = ScanStats::default();
        assert_eq!(
            tail_lines(b"ment\nx\ny\n", false, &mut stats),
            [b"x" as &[u8], b"y"]
        );
        assert_eq!(stats.truncated, 1);
        let mut stats = ScanStats::default();
        assert_eq!(tail_lines(b"x\ny", true, &mut stats), [b"x" as &[u8]]);
        assert!(stats.partial_tail);
        let mut stats = ScanStats::default();
        assert!(tail_lines(b"no newline at all", false, &mut stats).is_empty());
        assert_eq!(stats.truncated, 1);
    }
}
