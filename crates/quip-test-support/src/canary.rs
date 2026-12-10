//! Canary secrets and a scanner that proves no encoding of them leaked.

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
/// set of canaries.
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
    /// The file path, or the label of a byte source.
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

    /// Leaves `path` and everything below it out of directory scans.
    pub fn exclude(mut self, path: impl AsRef<Path>) -> Self {
        let path = path.as_ref();
        self.excluded
            .push(fs::canonicalize(path).unwrap_or_else(|_| path.to_owned()));
        self
    }

    /// Every occurrence of every variant of `canaries`. A missing file or
    /// directory source panics, so a mistyped path cannot pass a scan.
    pub fn hits(&self, canaries: &[Canary]) -> Vec<Hit> {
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
        let mut hits = Vec::new();
        for source in &self.sources {
            match source {
                Source::Bytes(label, bytes) => {
                    scan(&mut bytes.as_slice(), label, &needles, &mut hits)
                        .expect("reading memory cannot fail");
                }
                Source::File(path) => {
                    let mut file = File::open(path).unwrap_or_else(|error| {
                        panic!("cannot open scan source {path:?}: {error}")
                    });
                    scan(&mut file, &path.to_string_lossy(), &needles, &mut hits)
                        .unwrap_or_else(|error| panic!("cannot read {path:?}: {error}"));
                }
                Source::Dir(path) => {
                    let root = fs::canonicalize(path).unwrap_or_else(|error| {
                        panic!("cannot resolve scan source {path:?}: {error}")
                    });
                    assert!(root.is_dir(), "scan source {path:?} is not a directory");
                    let mut files = Vec::new();
                    self.walk(&root, &mut files);
                    for file in files {
                        // A file removed since the listing (a SQLite -shm, a
                        // temporary) can no longer leak anything.
                        let mut reader = match File::open(&file) {
                            Ok(reader) => reader,
                            Err(error) if error.kind() == ErrorKind::NotFound => continue,
                            Err(error) => panic!("cannot open {file:?}: {error}"),
                        };
                        scan(&mut reader, &file.to_string_lossy(), &needles, &mut hits)
                            .unwrap_or_else(|error| panic!("cannot read {file:?}: {error}"));
                    }
                }
            }
        }
        hits
    }

    /// Panics, listing every occurrence, if any variant of any canary appears.
    pub fn assert_absent(&self, canaries: &[Canary]) {
        let hits = self.hits(canaries);
        assert!(
            hits.is_empty(),
            "{} canary occurrence(s) found:\n{}",
            hits.len(),
            lines(&hits)
        );
    }

    /// Panics unless every canary appears in the source named `label`: a byte
    /// source's label, or a file or directory path. This is the positive
    /// control that shows the scan could see the secret.
    pub fn assert_present(&self, canaries: &[Canary], label: &str) {
        let hits = self.hits(canaries);
        let missing: Vec<&str> = canaries
            .iter()
            .filter(|canary| {
                !hits.iter().any(|hit| {
                    hit.canary == canary.name
                        && (hit.source == label || Path::new(&hit.source).starts_with(label))
                })
            })
            .map(|canary| canary.name.as_str())
            .collect();
        assert!(
            missing.is_empty(),
            "{missing:?} not found in {label}; occurrences elsewhere:\n{}",
            lines(&hits)
        );
    }

    fn walk(&self, path: &Path, files: &mut Vec<PathBuf>) {
        if self
            .excluded
            .iter()
            .any(|excluded| path.starts_with(excluded))
        {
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
                self.walk(&path.join(child), files);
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

/// Searches `reader` in chunks that overlap by one byte less than the longest
/// needle, so an occurrence split across two reads is found exactly once, and
/// appends the occurrences in offset order.
fn scan(
    reader: &mut impl Read,
    source: &str,
    needles: &[Needle<'_>],
    hits: &mut Vec<Hit>,
) -> io::Result<()> {
    let longest = needles
        .iter()
        .map(|needle| needle.bytes.len())
        .max()
        .unwrap_or(1);
    let first = hits.len();
    let mut window = Vec::with_capacity(CHUNK + longest);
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
            return Ok(());
        }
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
