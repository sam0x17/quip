//! The external bundle: how a client uploads a Claude Code session or a
//! Codex rollout, with any Claude tool-result sidecars, as one file.
//!
//! Plain JSON header lines frame raw byte blocks, so content is not inflated
//! by base64 inside the payload (the transfer protocol already base64-encodes
//! each chunk it sends):
//!
//! ```text
//! {"type":"quip_external_bundle","version":1,"agent":"claude_code","external_session_id":"…","files":2,"created_by":"quip 0.1.0"}
//! {"type":"file","name":"transcript.jsonl","role":"transcript","source_file":"….jsonl","source_path_sha256":"…","source_size":3150211,"consumed_bytes":3150100,"mtime_ms":1796824700000,"encoding":"identity","bytes":3150100,"sha256":"…"}
//! <exactly 3150100 raw bytes>\n
//! {"type":"file","name":"tool-results/toolu_01Abc.txt","role":"sidecar","encoding":"identity","bytes":81234,"sha256":"…"}
//! <exactly 81234 raw bytes>\n
//! {"type":"end","sha256":"<sha256 of every byte before this line>"}
//! ```
//!
//! File names are labels, never paths: `transcript.jsonl` or
//! `tool-results/<id>.txt` with an id of 1 to 128 characters of
//! `[A-Za-z0-9_-]`. No source path is uploaded, only its basename and the
//! SHA-256 of its canonical path. Only a Codex transcript may be
//! zstd-compressed; only the daemon decompresses it.

use crate::lines::sha256_hex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    borrow::Cow,
    fmt,
    io::{self, BufRead, Read},
};

/// The `type` of a bundle's first line.
pub const BUNDLE_TYPE: &str = "quip_external_bundle";
/// The bundle format version this crate writes and reads.
pub const BUNDLE_VERSION: u32 = 1;
/// The transcript's label.
pub const TRANSCRIPT_NAME: &str = "transcript.jsonl";
/// The directory label of Claude tool-result sidecars.
pub const SIDECAR_PREFIX: &str = "tool-results/";
/// The largest transcript a bundle carries, after decompression.
pub const MAX_TRANSCRIPT_BYTES: u64 = 256 * 1024 * 1024;
/// The most sidecar bytes one bundle carries.
pub const MAX_SIDECAR_BYTES: u64 = 64 * 1024 * 1024;
/// The most sidecars one bundle carries.
pub const MAX_SIDECARS: usize = 2_048;
/// Header lines are small; anything longer is not a bundle.
pub const MAX_HEADER_LINE_BYTES: usize = 64 * 1024;
/// The largest bundle: the transcript, every sidecar and room for headers.
pub const MAX_BUNDLE_BYTES: u64 =
    MAX_TRANSCRIPT_BYTES + MAX_SIDECAR_BYTES + (MAX_SIDECARS as u64 + 2) * 1024;

/// Which tool wrote the transcript.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BundleAgent {
    ClaudeCode,
    Codex,
    Antigravity,
}

/// How a file's bytes are stored in the bundle.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Encoding {
    #[default]
    Identity,
    /// A `.jsonl.zst` Codex rollout, as Codex wrote it.
    Zstd,
}

/// What the bundle is about.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BundleHeader {
    pub agent: BundleAgent,
    /// The Claude session id or the Codex thread id, from the file name.
    pub external_session_id: String,
    /// The program that wrote the bundle, such as `quip 0.1.0`.
    pub created_by: String,
}

/// Facts about the transcript file the client read.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptSource {
    /// The file's basename.
    pub source_file: String,
    /// SHA-256 of the file's canonical path, which identifies the source
    /// without uploading the path.
    pub source_path_sha256: String,
    /// The file's size when it was read.
    pub source_size: u64,
    /// The bytes read: up to the last newline, or the whole file when it is
    /// compressed.
    pub consumed_bytes: u64,
    pub mtime_ms: u64,
}

/// The transcript to encode or as decoded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Transcript<'a> {
    pub source: TranscriptSource,
    pub encoding: Encoding,
    pub bytes: Cow<'a, [u8]>,
}

/// One Claude tool-result sidecar, by the id in its label.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sidecar<'a> {
    pub id: String,
    pub bytes: Cow<'a, [u8]>,
}

/// Whether `id` may name a sidecar: 1 to 128 characters of `[A-Za-z0-9_-]`.
pub fn is_sidecar_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

/// Whether `name` is a label a bundle may carry.
pub fn is_label(name: &str) -> bool {
    name == TRANSCRIPT_NAME
        || name
            .strip_prefix(SIDECAR_PREFIX)
            .and_then(|rest| rest.strip_suffix(".txt"))
            .is_some_and(is_sidecar_id)
}

/// An encoded bundle: its parts in order, borrowing the file bytes.
#[derive(Clone, Debug)]
pub struct EncodedBundle<'a> {
    pub parts: Vec<Cow<'a, [u8]>>,
    pub length: u64,
    /// SHA-256 of the whole bundle.
    pub sha256: String,
}

impl EncodedBundle<'_> {
    /// The bundle as one buffer.
    pub fn to_vec(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(usize::try_from(self.length).unwrap_or(0));
        for part in &self.parts {
            bytes.extend_from_slice(part);
        }
        bytes
    }
}

/// Why a bundle could not be written or read.
#[derive(Debug)]
pub enum BundleError {
    /// A digest did not match: the bytes changed in transit.
    Corrupt,
    /// The bundle breaks the format; the text names the rule, never content.
    Invalid(&'static str),
    /// A file or the bundle is over a limit.
    TooLarge {
        what: &'static str,
        limit: u64,
    },
    Io(io::Error),
}

impl fmt::Display for BundleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Corrupt => f.write_str("The upload was corrupted; nothing was imported."),
            Self::Invalid(rule) => write!(f, "the import bundle is invalid: {rule}"),
            Self::TooLarge { what, limit } => {
                write!(f, "the {what} is larger than {} MiB", limit / (1024 * 1024))
            }
            Self::Io(error) => write!(f, "cannot read the import bundle: {error}"),
        }
    }
}

impl std::error::Error for BundleError {}

impl From<io::Error> for BundleError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HeaderLine {
    #[serde(rename = "type")]
    kind: String,
    version: u32,
    agent: BundleAgent,
    external_session_id: String,
    files: u64,
    created_by: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Role {
    Transcript,
    Sidecar,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileLine {
    #[serde(rename = "type")]
    kind: String,
    name: String,
    role: Role,
    #[serde(flatten, default, skip_serializing_if = "Option::is_none")]
    source: Option<TranscriptSource>,
    #[serde(default)]
    encoding: Encoding,
    bytes: u64,
    sha256: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct EndLine {
    #[serde(rename = "type")]
    kind: String,
    sha256: String,
}

fn line(value: &impl Serialize) -> Vec<u8> {
    let mut bytes = serde_json::to_vec(value).expect("bundle lines serialize");
    bytes.push(b'\n');
    bytes
}

fn valid_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

fn valid_digest(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// A basename the import ledger accepts: no separator and no control
/// character.
fn valid_source(source: &TranscriptSource) -> bool {
    !source.source_file.is_empty()
        && source.source_file.len() <= 255
        && !source.source_file.contains('/')
        && !source.source_file.chars().any(char::is_control)
        && source.source_file != "."
        && source.source_file != ".."
        && valid_digest(&source.source_path_sha256)
}

/// Encodes a bundle. Sidecars are only for Claude Code transcripts, and only
/// a Codex transcript may be compressed.
pub fn encode<'a>(
    header: &BundleHeader,
    transcript: &'a Transcript<'a>,
    sidecars: &'a [Sidecar<'a>],
) -> Result<EncodedBundle<'a>, BundleError> {
    check_contents(header.agent, transcript, sidecars.len())?;
    if !valid_session_id(&header.external_session_id) {
        return Err(BundleError::Invalid("the session id is not a plain id"));
    }
    if header.created_by.len() > 256 || header.created_by.chars().any(char::is_control) {
        return Err(BundleError::Invalid("the producer name is invalid"));
    }
    if transcript.bytes.len() as u64 > MAX_TRANSCRIPT_BYTES {
        return Err(BundleError::TooLarge {
            what: "transcript",
            limit: MAX_TRANSCRIPT_BYTES,
        });
    }
    let mut sidecar_bytes = 0_u64;
    for sidecar in sidecars {
        if !is_sidecar_id(&sidecar.id) {
            return Err(BundleError::Invalid("a sidecar id is not a plain id"));
        }
        sidecar_bytes = sidecar_bytes.saturating_add(sidecar.bytes.len() as u64);
    }
    if sidecar_bytes > MAX_SIDECAR_BYTES {
        return Err(BundleError::TooLarge {
            what: "set of tool-result sidecars",
            limit: MAX_SIDECAR_BYTES,
        });
    }
    let mut parts: Vec<Cow<'a, [u8]>> = Vec::with_capacity(2 * sidecars.len() + 4);
    parts.push(Cow::Owned(line(&HeaderLine {
        kind: BUNDLE_TYPE.into(),
        version: BUNDLE_VERSION,
        agent: header.agent,
        external_session_id: header.external_session_id.clone(),
        files: 1 + sidecars.len() as u64,
        created_by: header.created_by.clone(),
    })));
    let mut push_file = |name: String,
                         role: Role,
                         source: Option<TranscriptSource>,
                         encoding: Encoding,
                         bytes: &'a [u8]| {
        parts.push(Cow::Owned(line(&FileLine {
            kind: "file".into(),
            name,
            role,
            source,
            encoding,
            bytes: bytes.len() as u64,
            sha256: sha256_hex(bytes),
        })));
        parts.push(Cow::Borrowed(bytes));
        parts.push(Cow::Borrowed(b"\n"));
    };
    push_file(
        TRANSCRIPT_NAME.into(),
        Role::Transcript,
        Some(transcript.source.clone()),
        transcript.encoding,
        &transcript.bytes,
    );
    for sidecar in sidecars {
        push_file(
            format!("{SIDECAR_PREFIX}{}.txt", sidecar.id),
            Role::Sidecar,
            None,
            Encoding::Identity,
            &sidecar.bytes,
        );
    }
    let mut hash = Sha256::new();
    let mut length = 0_u64;
    for part in &parts {
        hash.update(part);
        length += part.len() as u64;
    }
    let body = hex(&hash.clone().finalize());
    let end = line(&EndLine {
        kind: "end".into(),
        sha256: body,
    });
    hash.update(&end);
    length += end.len() as u64;
    parts.push(Cow::Owned(end));
    Ok(EncodedBundle {
        parts,
        length,
        sha256: hex(&hash.finalize()),
    })
}

fn check_contents(
    agent: BundleAgent,
    transcript: &Transcript<'_>,
    sidecars: usize,
) -> Result<(), BundleError> {
    if !valid_source(&transcript.source) {
        return Err(BundleError::Invalid(
            "the transcript's file name or path digest is invalid",
        ));
    }
    if agent != BundleAgent::Codex && transcript.encoding == Encoding::Zstd {
        return Err(BundleError::Invalid(
            "only a Codex transcript may be compressed",
        ));
    }
    if agent != BundleAgent::ClaudeCode && sidecars > 0 {
        return Err(BundleError::Invalid(
            "only a Claude Code bundle can have sidecars",
        ));
    }
    if sidecars > MAX_SIDECARS {
        return Err(BundleError::TooLarge {
            what: "number of tool-result sidecars",
            limit: MAX_SIDECARS as u64,
        });
    }
    Ok(())
}

fn hex(digest: &[u8]) -> String {
    let mut text = String::with_capacity(digest.len() * 2);
    for byte in digest {
        text.push(char::from(b"0123456789abcdef"[usize::from(byte >> 4)]));
        text.push(char::from(b"0123456789abcdef"[usize::from(byte & 15)]));
    }
    text
}

/// A verified bundle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedBundle {
    pub header: BundleHeader,
    pub transcript: Transcript<'static>,
    /// SHA-256 of the transcript's bytes as uploaded (compressed when the
    /// rollout is).
    pub transcript_sha256: String,
    pub sidecars: Vec<Sidecar<'static>>,
    /// SHA-256 of the whole bundle.
    pub sha256: String,
}

/// Reads and verifies a whole bundle: its structure, labels, limits, every
/// file's digest and the trailing digest. Nothing after the end line is
/// allowed.
pub fn decode(reader: impl BufRead) -> Result<DecodedBundle, BundleError> {
    let mut reader = Hashing {
        inner: reader,
        hash: Sha256::new(),
        read: 0,
    };
    let first = read_line(&mut reader)?;
    let header: HeaderLine = serde_json::from_slice(&first)
        .map_err(|_| BundleError::Invalid("the first line is not a bundle header"))?;
    if header.kind != BUNDLE_TYPE {
        return Err(BundleError::Invalid(
            "the first line is not a bundle header",
        ));
    }
    if header.version != BUNDLE_VERSION {
        return Err(BundleError::Invalid(
            "the bundle version is not supported by this Quip",
        ));
    }
    if !valid_session_id(&header.external_session_id) {
        return Err(BundleError::Invalid("the session id is not a plain id"));
    }
    if header.created_by.len() > 256 || header.created_by.chars().any(char::is_control) {
        return Err(BundleError::Invalid("the producer name is invalid"));
    }
    if header.files == 0 || header.files > MAX_SIDECARS as u64 + 1 {
        return Err(BundleError::Invalid("the file count is out of range"));
    }
    let mut transcript: Option<(Transcript<'static>, String)> = None;
    let mut sidecars: Vec<Sidecar<'static>> = Vec::new();
    let mut sidecar_bytes = 0_u64;
    for index in 0..header.files {
        let file: FileLine = serde_json::from_slice(&read_line(&mut reader)?)
            .map_err(|_| BundleError::Invalid("a file header is malformed"))?;
        if file.kind != "file" || !is_label(&file.name) || !valid_digest(&file.sha256) {
            return Err(BundleError::Invalid("a file header is malformed"));
        }
        let limit = match (index, file.role) {
            (0, Role::Transcript) if file.name == TRANSCRIPT_NAME => MAX_TRANSCRIPT_BYTES,
            (0, _) => return Err(BundleError::Invalid("the transcript must come first")),
            (_, Role::Sidecar) if file.name != TRANSCRIPT_NAME => {
                MAX_SIDECAR_BYTES.saturating_sub(sidecar_bytes)
            }
            _ => return Err(BundleError::Invalid("the bundle repeats its transcript")),
        };
        if file.bytes > limit {
            return Err(BundleError::TooLarge {
                what: if index == 0 {
                    "transcript"
                } else {
                    "set of tool-result sidecars"
                },
                limit: if index == 0 {
                    MAX_TRANSCRIPT_BYTES
                } else {
                    MAX_SIDECAR_BYTES
                },
            });
        }
        let length = usize::try_from(file.bytes)
            .map_err(|_| BundleError::Invalid("a file is too large for this machine"))?;
        let mut bytes = vec![0_u8; length];
        reader.read_exact(&mut bytes).map_err(truncated)?;
        let mut newline = [0_u8; 1];
        reader.read_exact(&mut newline).map_err(truncated)?;
        if newline != *b"\n" {
            return Err(BundleError::Invalid(
                "a file's bytes do not end where declared",
            ));
        }
        let digest = sha256_hex(&bytes);
        if digest != file.sha256 {
            return Err(BundleError::Corrupt);
        }
        match file.role {
            Role::Transcript => {
                let source = file
                    .source
                    .ok_or(BundleError::Invalid("the transcript has no source facts"))?;
                let decoded = Transcript {
                    source,
                    encoding: file.encoding,
                    bytes: Cow::Owned(bytes),
                };
                transcript = Some((decoded, digest));
            }
            Role::Sidecar => {
                if file.source.is_some() || file.encoding != Encoding::Identity {
                    return Err(BundleError::Invalid("a sidecar header is malformed"));
                }
                let id = file
                    .name
                    .strip_prefix(SIDECAR_PREFIX)
                    .and_then(|rest| rest.strip_suffix(".txt"))
                    .unwrap_or_default()
                    .to_owned();
                if sidecars.iter().any(|sidecar| sidecar.id == id) {
                    return Err(BundleError::Invalid("the bundle repeats a sidecar"));
                }
                sidecar_bytes += file.bytes;
                sidecars.push(Sidecar {
                    id,
                    bytes: Cow::Owned(bytes),
                });
            }
        }
    }
    let (transcript, transcript_sha256) =
        transcript.ok_or(BundleError::Invalid("the bundle has no transcript"))?;
    check_contents(header.agent, &transcript, sidecars.len())?;
    let body = hex(&reader.hash.clone().finalize());
    let end: EndLine = serde_json::from_slice(&read_line(&mut reader)?)
        .map_err(|_| BundleError::Invalid("the bundle has no end line"))?;
    if end.kind != "end" {
        return Err(BundleError::Invalid("the bundle has no end line"));
    }
    if end.sha256 != body {
        return Err(BundleError::Corrupt);
    }
    let mut extra = [0_u8; 1];
    if reader.read(&mut extra)? != 0 {
        return Err(BundleError::Invalid("bytes follow the end line"));
    }
    Ok(DecodedBundle {
        header: BundleHeader {
            agent: header.agent,
            external_session_id: header.external_session_id,
            created_by: header.created_by,
        },
        transcript,
        transcript_sha256,
        sidecars,
        sha256: hex(&reader.hash.finalize()),
    })
}

/// Whether a file's first line is a bundle header, and for which agent.
pub fn sniff(first_line: &[u8]) -> Option<BundleAgent> {
    #[derive(Deserialize)]
    struct Probe<'a> {
        #[serde(rename = "type", borrow)]
        kind: &'a str,
        agent: Option<BundleAgent>,
    }
    serde_json::from_slice::<Probe<'_>>(first_line)
        .ok()
        .filter(|probe| probe.kind == BUNDLE_TYPE)
        .and_then(|probe| probe.agent)
}

fn truncated(error: io::Error) -> BundleError {
    if error.kind() == io::ErrorKind::UnexpectedEof {
        BundleError::Invalid("the bundle ends early")
    } else {
        BundleError::Io(error)
    }
}

/// A header line without its newline, at most [`MAX_HEADER_LINE_BYTES`].
fn read_line(reader: &mut impl BufRead) -> Result<Vec<u8>, BundleError> {
    let mut line = Vec::new();
    reader
        .take(MAX_HEADER_LINE_BYTES as u64 + 1)
        .read_until(b'\n', &mut line)?;
    if line.last() != Some(&b'\n') {
        return Err(if line.len() > MAX_HEADER_LINE_BYTES {
            BundleError::Invalid("a header line is too long")
        } else {
            BundleError::Invalid("the bundle ends early")
        });
    }
    line.pop();
    Ok(line)
}

/// Hashes every byte read through it.
struct Hashing<R> {
    inner: R,
    hash: Sha256,
    read: u64,
}

impl<R: BufRead> Read for Hashing<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let count = self.inner.read(buffer)?;
        self.hash.update(&buffer[..count]);
        self.read += count as u64;
        if self.read > MAX_BUNDLE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the bundle is over its size limit",
            ));
        }
        Ok(count)
    }
}

impl<R: BufRead> BufRead for Hashing<R> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        self.inner.fill_buf()
    }

    fn consume(&mut self, amount: usize) {
        if let Ok(buffer) = self.inner.fill_buf() {
            let amount = amount.min(buffer.len());
            self.hash.update(&buffer[..amount]);
            self.read += amount as u64;
        }
        self.inner.consume(amount);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source() -> TranscriptSource {
        TranscriptSource {
            source_file: "5b0e8c1e-2f4a-4c1e-9a53-0d6f2c7e9b11.jsonl".into(),
            source_path_sha256: "a".repeat(64),
            source_size: 12,
            consumed_bytes: 10,
            mtime_ms: 1,
        }
    }

    fn header(agent: BundleAgent) -> BundleHeader {
        BundleHeader {
            agent,
            external_session_id: "5b0e8c1e-2f4a-4c1e-9a53-0d6f2c7e9b11".into(),
            created_by: "quip test".into(),
        }
    }

    fn transcript(bytes: &[u8]) -> Transcript<'_> {
        Transcript {
            source: source(),
            encoding: Encoding::Identity,
            bytes: Cow::Borrowed(bytes),
        }
    }

    #[test]
    fn a_bundle_round_trips_with_its_digests() {
        let body = transcript(b"{\"a\":1}\n{\"b\":2}\n");
        let sidecars = [Sidecar {
            id: "toolu_01Abc".into(),
            bytes: Cow::Borrowed(b"full output\nwith \"quotes\"\n"),
        }];
        let encoded = encode(&header(BundleAgent::ClaudeCode), &body, &sidecars).unwrap();
        let bytes = encoded.to_vec();
        assert_eq!(bytes.len() as u64, encoded.length);
        assert_eq!(sha256_hex(&bytes), encoded.sha256);
        assert_eq!(
            sniff(bytes.split(|b| *b == b'\n').next().unwrap()),
            Some(BundleAgent::ClaudeCode)
        );
        let decoded = decode(&bytes[..]).unwrap();
        assert_eq!(decoded.header, header(BundleAgent::ClaudeCode));
        assert_eq!(decoded.transcript.bytes.as_ref(), body.bytes.as_ref());
        assert_eq!(decoded.transcript.source, source());
        assert_eq!(decoded.transcript_sha256, sha256_hex(&body.bytes));
        assert_eq!(decoded.sidecars.len(), 1);
        assert_eq!(decoded.sidecars[0].id, "toolu_01Abc");
        assert_eq!(decoded.sha256, encoded.sha256);
    }

    #[test]
    fn a_changed_byte_is_reported_as_corruption() {
        let body = transcript(b"{\"a\":1}\n");
        let mut bytes = encode(&header(BundleAgent::Codex), &body, &[])
            .unwrap()
            .to_vec();
        let position = bytes
            .windows(7)
            .position(|window| window == b"{\"a\":1}")
            .unwrap();
        bytes[position + 5] = b'2';
        assert!(matches!(decode(&bytes[..]), Err(BundleError::Corrupt)));
        // A changed end digest is corruption too.
        let mut bytes = encode(&header(BundleAgent::Codex), &body, &[])
            .unwrap()
            .to_vec();
        let end = bytes.len() - 4;
        bytes[end] = if bytes[end] == b'0' { b'1' } else { b'0' };
        assert!(matches!(decode(&bytes[..]), Err(BundleError::Corrupt)));
    }

    #[test]
    fn labels_are_never_paths() {
        assert!(is_label("transcript.jsonl"));
        assert!(is_label("tool-results/toolu_01Abc.txt"));
        for bad in [
            "../transcript.jsonl",
            "tool-results/../../.ssh/id_ed25519.txt",
            "tool-results/a/b.txt",
            "tool-results/.txt",
            "/etc/passwd",
            "tool-results/a.b.txt",
            "tool-results/x.json",
        ] {
            assert!(!is_label(bad), "{bad}");
        }
        assert!(!is_sidecar_id(&"a".repeat(129)));
        // A crafted header naming a path is refused before any byte is read.
        let crafted = format!(
            "{}\n{}\nx\n",
            serde_json::json!({"type":BUNDLE_TYPE,"version":1,"agent":"claude_code",
                "external_session_id":"5b0e8c1e-2f4a-4c1e-9a53-0d6f2c7e9b11","files":1,
                "created_by":"x"}),
            serde_json::json!({"type":"file","name":"../../etc/passwd","role":"transcript",
                "source_file":"a.jsonl","source_path_sha256":"a".repeat(64),"source_size":1,
                "consumed_bytes":1,"mtime_ms":0,"encoding":"identity","bytes":1,
                "sha256":sha256_hex(b"x")})
        );
        assert!(matches!(
            decode(crafted.as_bytes()),
            Err(BundleError::Invalid(_))
        ));
    }

    #[test]
    fn contents_follow_each_agent_s_rules() {
        let mut compressed = transcript(b"\x28\xb5\x2f\xfd");
        compressed.encoding = Encoding::Zstd;
        assert!(encode(&header(BundleAgent::ClaudeCode), &compressed, &[]).is_err());
        assert!(encode(&header(BundleAgent::Codex), &compressed, &[]).is_ok());
        let body = transcript(b"x\n");
        let sidecar = [Sidecar {
            id: "a".into(),
            bytes: Cow::Borrowed(b"x"),
        }];
        assert!(encode(&header(BundleAgent::Codex), &body, &sidecar).is_err());
        let bad_id = [Sidecar {
            id: "../a".into(),
            bytes: Cow::Borrowed(b"x"),
        }];
        assert!(encode(&header(BundleAgent::ClaudeCode), &body, &bad_id).is_err());
        for name in ["dir/a.jsonl", "a\nb.jsonl", "a\u{7}.jsonl", "a\0.jsonl"] {
            let mut named = transcript(b"x\n");
            named.source.source_file = name.into();
            assert!(
                encode(&header(BundleAgent::ClaudeCode), &named, &[]).is_err(),
                "{name:?}"
            );
        }
    }

    #[test]
    fn truncated_and_padded_bundles_are_refused() {
        let body = transcript(b"{\"a\":1}\n");
        let bytes = encode(&header(BundleAgent::Codex), &body, &[])
            .unwrap()
            .to_vec();
        for cut in [10, bytes.len() / 2, bytes.len() - 1] {
            assert!(decode(&bytes[..cut]).is_err(), "{cut}");
        }
        let mut padded = bytes.clone();
        padded.push(b'x');
        assert!(matches!(
            decode(&padded[..]),
            Err(BundleError::Invalid("bytes follow the end line"))
        ));
        assert!(matches!(
            decode(&b"{\"type\":\"session\",\"version\":3}\n"[..]),
            Err(BundleError::Invalid(_))
        ));
    }
}
