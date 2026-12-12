//! Canary secrets and a scanner that proves no encoding of them leaked.
//!
//! The scan compares bytes, so it finds an occurrence only where the bytes
//! are contiguous. SQLite breaks that assumption: a value longer than a page
//! continues on overflow pages that each start with a 4-byte page pointer,
//! and a write-ahead log puts a 24-byte header before each page. A canary
//! placed across one of those boundaries is not in the file as one run of
//! bytes (about 1% of placements in a 15 KB value with 4 KiB pages).
//! [`SecretScan::assert_absent`] therefore refuses to call a canary absent
//! from a SQLite database, write-ahead log or rollback journal; exclude those
//! files and check their rows instead.

use base64::{
    Engine,
    engine::general_purpose::{STANDARD_NO_PAD, URL_SAFE_NO_PAD},
};
use std::{
    fmt,
    fs::{self, File},
    io::{self, ErrorKind, Read},
    path::{Path, PathBuf},
};
use uuid::Uuid;

/// A unique secret for one test, carried in the environment variable `name`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Canary {
    /// The variable that carries it: `QUIP_CANARY_<TAG>`.
    pub name: String,
    /// The secret: `QUIP_CANARY_<UUID v7>`, unique to this canary.
    pub value: String,
}

impl Canary {
    /// A canary named after `tag` (upper case, other characters as `_`).
    pub fn new(tag: &str) -> Self {
        Self::with_suffix(tag, "")
    }

    /// A canary whose value ends in `suffix`, for characters that encoders
    /// treat specially, such as `+/= &"\`.
    pub fn with_suffix(tag: &str, suffix: &str) -> Self {
        assert!(!tag.is_empty(), "a canary needs a tag");
        let tag: String = tag
            .chars()
            .map(|character| {
                if character.is_ascii_alphanumeric() {
                    character.to_ascii_uppercase()
                } else {
                    '_'
                }
            })
            .collect();
        Self {
            name: format!("QUIP_CANARY_{tag}"),
            value: format!("QUIP_CANARY_{}{suffix}", Uuid::now_v7().simple()),
        }
    }

    /// Every encoding of the value a scan looks for.
    pub fn variants(&self) -> Vec<Vec<u8>> {
        self.labeled_variants()
            .into_iter()
            .map(|(_, bytes)| bytes)
            .collect()
    }

    /// [`Canary::variants`] with the name of each encoding. Encodings that
    /// produce the same bytes appear once, under the first name.
    pub fn labeled_variants(&self) -> Vec<(&'static str, Vec<u8>)> {
        let value = self.value.as_bytes();
        let json = serde_json::to_string(&self.value).expect("a string serializes");
        let json = json[1..json.len() - 1].to_owned();
        let mut variants = vec![
            ("raw", value.to_vec()),
            ("JSON string", json.clone().into_bytes()),
            (
                "JSON string, escaped /",
                json.replace('/', r"\/").into_bytes(),
            ),
            ("percent-encoded, upper case", percent(value, UPPER, false)),
            ("percent-encoded, lower case", percent(value, LOWER, false)),
            ("form-encoded", percent(value, UPPER, true)),
            ("hex, lower case", hex(value, LOWER)),
            ("hex, upper case", hex(value, UPPER)),
        ];
        for (offset, label) in BASE64.into_iter().enumerate() {
            variants.push((label, aligned_base64(&STANDARD_NO_PAD, value, offset)));
        }
        for (offset, label) in URL_SAFE_BASE64.into_iter().enumerate() {
            variants.push((label, aligned_base64(&URL_SAFE_NO_PAD, value, offset)));
        }
        let mut entry = format!("{}={}", self.name, self.value).into_bytes();
        entry.push(0);
        variants.push(("environment entry", entry));

        let mut unique: Vec<(&'static str, Vec<u8>)> = Vec::new();
        for (label, bytes) in variants {
            if !unique.iter().any(|(_, seen)| *seen == bytes) {
                unique.push((label, bytes));
            }
        }
        unique
    }
}

const BASE64: [&str; 3] = ["base64, offset 0", "base64, offset 1", "base64, offset 2"];
const URL_SAFE_BASE64: [&str; 3] = [
    "URL-safe base64, offset 0",
    "URL-safe base64, offset 1",
    "URL-safe base64, offset 2",
];

/// The base64 characters that depend only on `value` when it starts `offset`
/// bytes into a three-byte group of a larger encoded document. Characters that
/// share bits with the bytes before or after it are left out.
fn aligned_base64(engine: &impl Engine, value: &[u8], offset: usize) -> Vec<u8> {
    let mut document = vec![0; offset];
    document.extend_from_slice(value);
    let encoded = engine.encode(&document);
    let first = (8 * offset).div_ceil(6);
    let end = 8 * (offset + value.len()) / 6;
    encoded.as_bytes()[first..end].to_vec()
}

const UPPER: &[u8; 16] = b"0123456789ABCDEF";
const LOWER: &[u8; 16] = b"0123456789abcdef";

fn hex(bytes: &[u8], digits: &[u8; 16]) -> Vec<u8> {
    bytes
        .iter()
        .flat_map(|byte| {
            [
                digits[usize::from(byte >> 4)],
                digits[usize::from(byte & 15)],
            ]
        })
        .collect()
}

/// RFC 3986 percent-encoding of everything but unreserved characters, or with
/// `form`, `application/x-www-form-urlencoded` (space as `+`).
fn percent(bytes: &[u8], digits: &[u8; 16], form: bool) -> Vec<u8> {
    let mut encoded = Vec::with_capacity(bytes.len());
    for &byte in bytes {
        let kept = byte.is_ascii_alphanumeric()
            || if form {
                b"*-._".contains(&byte)
            } else {
                b"-._~".contains(&byte)
            };
        if kept {
            encoded.push(byte);
        } else if form && byte == b' ' {
            encoded.push(b'+');
        } else {
            encoded.extend([
                b'%',
                digits[usize::from(byte >> 4)],
                digits[usize::from(byte & 15)],
            ]);
        }
    }
    encoded
}

/// Searches files, directory trees and captured bytes for every variant of a
/// set of canaries. See the [module documentation](self) for the SQLite files
/// a byte scan cannot clear.
#[derive(Clone, Debug, Default)]
pub struct SecretScan {
    sources: Vec<Source>,
    excluded: Vec<PathBuf>,
}

#[derive(Clone, Debug)]
enum Source {
    Dir(PathBuf),
    File(PathBuf),
    Bytes(String, Vec<u8>),
}

/// One occurrence of a canary variant.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
    /// The canary's variable name.
    pub canary: String,
    /// The encoding found, as in [`Canary::labeled_variants`].
    pub encoding: &'static str,
    /// The file's canonical path, or the label of a byte source.
    pub source: String,
    /// The byte offset of the occurrence in the source.
    pub offset: u64,
}

impl fmt::Display for Hit {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{} ({}) in {} at byte {}",
            self.canary, self.encoding, self.source, self.offset
        )
    }
}

const CHUNK: usize = 64 * 1024;

/// How many leading bytes [`sqlite_kind`] reads.
const HEAD: usize = 16;

/// A scanned source in which SQLite may have split a value.
struct Paged {
    source: String,
    kind: &'static str,
}

/// The kind of SQLite file a source is, from its first bytes or, for a log
/// whose header SQLite has not written yet, from the file name.
fn sqlite_kind(head: &[u8], path: Option<&Path>) -> Option<&'static str> {
    const WAL: [[u8; 4]; 2] = [[0x37, 0x7f, 0x06, 0x82], [0x37, 0x7f, 0x06, 0x83]];
    const JOURNAL: [u8; 8] = [0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7];
    if head.starts_with(b"SQLite format 3\0") {
        return Some("SQLite database");
    }
    if WAL.iter().any(|magic| head.starts_with(magic)) {
        return Some("SQLite write-ahead log");
    }
    if head.starts_with(&JOURNAL) {
        return Some("SQLite rollback journal");
    }
    // A rollback journal's header stays zero until SQLite syncs it. An empty
    // log holds nothing.
    let name = path?.file_name()?.to_string_lossy();
    if head.is_empty() {
        None
    } else if name.ends_with("-wal") {
        Some("SQLite write-ahead log")
    } else if name.ends_with("-journal") {
        Some("SQLite rollback journal")
    } else {
        None
    }
}

struct Needle<'a> {
    canary: &'a str,
    encoding: &'static str,
    bytes: Vec<u8>,
}

impl SecretScan {
    /// A scan with no sources.
    pub fn new() -> Self {
        Self::default()
    }

    /// Scans every regular file below `path`. Symbolic links are not
    /// followed, and sockets, FIFOs and devices are skipped.
    pub fn dir(mut self, path: impl AsRef<Path>) -> Self {
        self.sources.push(Source::Dir(path.as_ref().to_owned()));
        self
    }

    /// Scans one file.
    pub fn file(mut self, path: impl AsRef<Path>) -> Self {
        self.sources.push(Source::File(path.as_ref().to_owned()));
        self
    }

    /// Scans captured output, a request body or similar under `label`.
    pub fn bytes(mut self, label: impl Into<String>, bytes: impl Into<Vec<u8>>) -> Self {
        self.sources.push(Source::Bytes(label.into(), bytes.into()));
        self
    }

    /// Leaves `path` and everything below it out of directory scans. The path
    /// is resolved when the scan runs, so it may name a file or directory
    /// that the test creates later.
    pub fn exclude(mut self, path: impl AsRef<Path>) -> Self {
        self.excluded.push(path.as_ref().to_owned());
        self
    }

    /// Every occurrence of every variant of `canaries`. A missing file or
    /// directory source panics, so a mistyped path cannot pass a scan.
    ///
    /// An occurrence that SQLite split across pages is not among the hits;
    /// use [`SecretScan::assert_absent`] to prove absence.
    pub fn hits(&self, canaries: &[Canary]) -> Vec<Hit> {
        self.search(canaries).0
    }

    /// The hits, and the sources in which SQLite may have split a value.
    fn search(&self, canaries: &[Canary]) -> (Vec<Hit>, Vec<Paged>) {
        let needles: Vec<Needle<'_>> = canaries
            .iter()
            .flat_map(|canary| {
                canary
                    .labeled_variants()
                    .into_iter()
                    .map(|(encoding, bytes)| Needle {
                        canary: &canary.name,
                        encoding,
                        bytes,
                    })
            })
            .collect();
        let excluded: Vec<PathBuf> = self.excluded.iter().map(|path| resolve(path)).collect();
        let mut hits = Vec::new();
        let mut paged = Vec::new();
        let mut note = |head: &[u8], source: &str, path: Option<&Path>| {
            if let Some(kind) = sqlite_kind(head, path) {
                paged.push(Paged {
                    source: source.to_owned(),
                    kind,
                });
            }
        };
        for source in &self.sources {
            match source {
                Source::Bytes(label, bytes) => {
                    let head = scan(&mut bytes.as_slice(), label, &needles, &mut hits)
                        .expect("reading memory cannot fail");
                    note(&head, label, None);
                }
                Source::File(path) => {
                    let mut file = File::open(path).unwrap_or_else(|error| {
                        panic!("cannot open scan source {path:?}: {error}")
                    });
                    let label = fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
                    let label = label.to_string_lossy();
                    let head = scan(&mut file, &label, &needles, &mut hits)
                        .unwrap_or_else(|error| panic!("cannot read {path:?}: {error}"));
                    note(&head, &label, Some(path));
                }
                Source::Dir(path) => {
                    let root = fs::canonicalize(path).unwrap_or_else(|error| {
                        panic!("cannot resolve scan source {path:?}: {error}")
                    });
                    assert!(root.is_dir(), "scan source {path:?} is not a directory");
                    let mut files = Vec::new();
                    Self::walk(&root, &excluded, &mut files);
                    for file in files {
                        // A file removed since the listing (a SQLite -shm, a
                        // temporary) can no longer leak anything.
                        let mut reader = match File::open(&file) {
                            Ok(reader) => reader,
                            Err(error) if error.kind() == ErrorKind::NotFound => continue,
                            Err(error) => panic!("cannot open {file:?}: {error}"),
                        };
                        let label = file.to_string_lossy();
                        let head = scan(&mut reader, &label, &needles, &mut hits)
                            .unwrap_or_else(|error| panic!("cannot read {file:?}: {error}"));
                        note(&head, &label, Some(&file));
                    }
                }
            }
        }
        (hits, paged)
    }

    /// Panics, listing every occurrence, if any variant of any canary appears.
    ///
    /// Also panics if a source is a SQLite database, write-ahead log or
    /// rollback journal, which can hold a canary split across pages where no
    /// byte scan sees it (see the [module documentation](self)). Exclude such
    /// files from directory scans and check their rows instead.
    pub fn assert_absent(&self, canaries: &[Canary]) {
        let (hits, paged) = self.search(canaries);
        assert!(
            hits.is_empty(),
            "{} canary occurrence(s) found:\n{}",
            hits.len(),
            lines(&hits)
        );
        let paged: Vec<String> = paged
            .iter()
            .map(|file| format!("  {} ({})", file.source, file.kind))
            .collect();
        assert!(
            paged.is_empty(),
            "a byte scan cannot show that the canaries are absent from {} SQLite file(s), \
             which can split a value across pages; exclude them and check their rows \
             instead:\n{}",
            paged.len(),
            paged.join("\n")
        );
    }

    /// Panics unless every canary appears in the source named `label`: a byte
    /// source's label, or a file or directory path, which may name the scanned
    /// files through symbolic links. This is the positive control that shows
    /// the scan could see the secret.
    pub fn assert_present(&self, canaries: &[Canary], label: &str) {
        let hits = self.hits(canaries);
        let canonical = fs::canonicalize(label).ok();
        let names_source = |source: &str| {
            let source = Path::new(source);
            source == Path::new(label)
                || source.starts_with(label)
                || canonical
                    .as_ref()
                    .is_some_and(|canonical| source.starts_with(canonical))
        };
        let missing: Vec<&str> = canaries
            .iter()
            .filter(|canary| {
                !hits
                    .iter()
                    .any(|hit| hit.canary == canary.name && names_source(&hit.source))
            })
            .map(|canary| canary.name.as_str())
            .collect();
        assert!(
            missing.is_empty(),
            "{missing:?} not found in {label}; occurrences elsewhere:\n{}",
            lines(&hits)
        );
    }

    /// Lists the regular files below `path`, in name order, outside `excluded`.
    fn walk(path: &Path, excluded: &[PathBuf], files: &mut Vec<PathBuf>) {
        if excluded.iter().any(|excluded| path.starts_with(excluded)) {
            return;
        }
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == ErrorKind::NotFound => return,
            Err(error) => panic!("cannot inspect {path:?}: {error}"),
        };
        if metadata.is_dir() {
            let mut children: Vec<_> = match fs::read_dir(path) {
                Ok(entries) => entries
                    .map(|entry| entry.expect("directory entry").file_name())
                    .collect(),
                Err(error) if error.kind() == ErrorKind::NotFound => return,
                Err(error) => panic!("cannot list {path:?}: {error}"),
            };
            children.sort();
            for child in children {
                Self::walk(&path.join(child), excluded, files);
            }
        } else if metadata.is_file() {
            files.push(path.to_owned());
        }
    }
}

fn lines(hits: &[Hit]) -> String {
    hits.iter()
        .map(|hit| format!("  {hit}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// `path` as a directory scan reports it: canonical when it exists, and
/// otherwise its nearest existing ancestor made canonical with the remaining
/// components appended.
fn resolve(path: &Path) -> PathBuf {
    let probe = if path.as_os_str().is_empty() {
        Path::new(".")
    } else {
        path
    };
    if let Ok(canonical) = fs::canonicalize(probe) {
        return canonical;
    }
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => resolve(parent).join(name),
        _ => path.to_owned(),
    }
}

/// Searches `reader` in chunks that overlap by one byte less than the longest
/// needle, so an occurrence split across two reads is found exactly once, and
/// appends the occurrences in offset order. Returns the source's first
/// [`HEAD`] bytes, or all of them if it is shorter.
fn scan(
    reader: &mut impl Read,
    source: &str,
    needles: &[Needle<'_>],
    hits: &mut Vec<Hit>,
) -> io::Result<Vec<u8>> {
    let longest = needles
        .iter()
        .map(|needle| needle.bytes.len())
        .max()
        .unwrap_or(1);
    let first = hits.len();
    let mut window = Vec::with_capacity(CHUNK + longest);
    let mut head = Vec::with_capacity(HEAD);
    let mut base = 0_u64;
    loop {
        let carried = window.len();
        window.resize(carried + CHUNK, 0);
        let read = loop {
            match reader.read(&mut window[carried..]) {
                Ok(read) => break read,
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        };
        window.truncate(carried + read);
        if read == 0 {
            hits[first..].sort_by_key(|hit| hit.offset);
            return Ok(head);
        }
        let missing = HEAD - head.len();
        head.extend(&window[carried..][..read.min(missing)]);
        for needle in needles {
            let length = needle.bytes.len();
            for (start, candidate) in window.windows(length).enumerate() {
                // An occurrence that ends in the carried bytes was reported
                // with the previous chunk.
                if start + length > carried && candidate == needle.bytes {
                    hits.push(Hit {
                        canary: needle.canary.to_owned(),
                        encoding: needle.encoding,
                        source: source.to_owned(),
                        offset: base + start as u64,
                    });
                }
            }
        }
        let consumed = window.len().saturating_sub(longest - 1);
        window.drain(..consumed);
        base += consumed as u64;
    }
}
