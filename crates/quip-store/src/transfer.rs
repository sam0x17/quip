//! Portable chat archives and readable HTML exports.
//!
//! A native export is one JSONL envelope: a header, every branch, every node
//! in its original order, any reviewed version 3 session import provenance (including the
//! original session bytes), metadata about any external conversation import (never
//! its source), the attachments those records reference, and a trailing
//! SHA-256 of all preceding bytes. Runs, tool invocations, goals, agents, mail
//! cursors, queued input, model preferences, and environment snapshots stay on
//! the machine that recorded them. Readers and writers stream records. Apart
//! from attachment digests, the reader keeps only the IDs that later records
//! may reference, so its memory is bounded by the record limits below.

mod export;
mod html;
mod import;

pub use html::HtmlHeader;
pub(crate) use html::utc;
pub use import::{IMPORTED_SYSTEM_PROMPT, SessionImportRequest, without_system_prompt};
pub(crate) use import::{
    is_read_only_copy, is_transferred_session, validate_payload as validate_imported_payload,
    with_reserved_kinds,
};

use crate::{foreign_import::ForeignImportMetadata, legacy_import::LegacyImportRevision, *};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::Deserialize;
use std::{
    collections::{HashMap, HashSet},
    io::{BufRead, Read, Write},
};

/// Largest number of conversation nodes in one export.
pub const MAX_EXPORT_NODES: u64 = 1_000_000;
/// Largest number of branches in one export. Reviewed session imports add branches
/// for every revision, so a chat can hold more branches than nodes.
pub const MAX_EXPORT_BRANCHES: u64 = 1_000_000;
/// Largest number of distinct attachments in one export.
pub const MAX_EXPORT_BLOBS: u64 = 100_000;
const MAX_EXPORT_LEGACY_REVISIONS: u64 = 10_000;
const MAX_EXPORT_LEGACY_ENTRIES: u64 = 4_000_000;
const MAX_EXPORT_FOREIGN_IMPORTS: u64 = 10_000;
/// A node record is at most 1 MiB; the rest leaves room for the envelope.
const MAX_LINE_BYTES: usize = MAX_RECORD_BYTES + 64 * 1024;
/// Raw attachment bytes per chunk record.
const CHUNK_BYTES: usize = 192 * 1024;
const MAX_NAME_BYTES: usize = 1024;

/// Facts about a completed export.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionExportSummary {
    pub bytes: u64,
    /// SHA-256 of every written byte.
    pub sha256: String,
    pub branches: u64,
    pub nodes: u64,
    pub blobs: u64,
}

/// A native export that passed every structural, reference and digest check.
/// Only [`inspect_session_export`] creates one, so an import can rely on it.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct InspectedSessionExport {
    /// SHA-256 of the complete file, which identifies it for idempotent import.
    pub sha256: String,
    pub format_version: u32,
    pub original_session_id: SessionId,
    pub name: String,
    pub cwd: String,
    pub created_at: TimestampMs,
    pub updated_at: TimestampMs,
    pub branches: u64,
    pub nodes: u64,
    pub blobs: u64,
    // An older journal reader cannot decode this source in copied provenance.
    has_antigravity: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Record {
    QuipSession(Header),
    Branch(BranchRecord),
    Node(Box<NodeRecord>),
    // Export files keep the first format's record names.
    #[serde(rename = "pi_revision")]
    LegacyRevision(Box<LegacyImportRevision>),
    #[serde(rename = "pi_entry")]
    LegacyEntry(LegacyEntryRecord),
    #[serde(rename = "pi_branch")]
    LegacyBranch(LegacyBranchRecord),
    /// An external conversation import: metadata only. The source stays in the
    /// journal that imported it.
    ForeignImport(Box<ForeignImportMetadata>),
    /// Introduces the chunk records that carry this attachment's bytes.
    Blob(BlobRef),
    BlobChunk(ChunkRecord),
    End(EndRecord),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    format_version: u32,
    producer: String,
    exported_at: TimestampMs,
    session: HeaderSession,
    counts: Counts,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HeaderSession {
    id: SessionId,
    name: String,
    /// Recorded for reference. An import binds a directory chosen on its own machine.
    cwd: String,
    created_at: TimestampMs,
    updated_at: TimestampMs,
    active_branch: BranchId,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Counts {
    branches: u64,
    nodes: u64,
    // Export files keep the first format's count names.
    #[serde(rename = "pi_revisions")]
    legacy_revisions: u64,
    #[serde(rename = "pi_entries")]
    legacy_entries: u64,
    #[serde(rename = "pi_branches")]
    legacy_branches: u64,
    /// Absent unless the chat holds an external conversation import, so other
    /// exports keep the format older releases read.
    #[serde(default, skip_serializing_if = "is_zero")]
    foreign_imports: u64,
    blobs: u64,
    blob_bytes: u64,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BranchRecord {
    id: BranchId,
    head: Option<NodeId>,
    context_revision: Revision,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct NodeRecord {
    id: NodeId,
    branch: BranchId,
    parent: Option<NodeId>,
    created_at: TimestampMs,
    payload: NodePayload,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyEntryRecord {
    revision: Revision,
    source_id: String,
    source_parent_id: Option<String>,
    source_line: u64,
    source_sha256: String,
    node: NodeId,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyBranchRecord {
    revision: Revision,
    position: u64,
    branch: BranchId,
    imported_head: Option<NodeId>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ChunkRecord {
    offset: u64,
    base64: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct EndRecord {
    /// SHA-256 of every preceding byte, including line terminators.
    sha256: String,
}

fn invalid(message: impl Into<String>) -> StoreError {
    StoreError::Invalid(message.into())
}

fn hex(digest: &[u8]) -> String {
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn valid_digest(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Call `visit` for each attachment a payload references. Embedded JSON values,
/// such as tool arguments and opaque imported records, are never interpreted.
pub(super) fn payload_blobs(
    payload: &NodePayload,
    mut visit: impl FnMut(&BlobRef) -> Result<()>,
) -> Result<()> {
    let content = match payload {
        NodePayload::Message(message) => &message.content,
        NodePayload::InterruptedAssistant { content, .. }
        | NodePayload::CustomMessage { content, .. } => content,
        NodePayload::ContextEdit {
            replacement: Some(content),
            ..
        } => content,
        NodePayload::AgentMail { items, .. } => {
            for item in items {
                for source in &item.item.mail.attachments {
                    visit(source)?;
                }
            }
            return Ok(());
        }
        NodePayload::ContextEdit {
            replacement: None, ..
        }
        | NodePayload::UserShell(_)
        | NodePayload::SystemPatch(_)
        | NodePayload::Compaction { .. }
        | NodePayload::BranchSummary { .. }
        | NodePayload::ImportedMetadata(_)
        | NodePayload::ImportedOpaque { .. } => return Ok(()),
    };
    for block in content {
        match block {
            ContentBlock::Image { source }
            | ContentBlock::Resource { source, .. }
            | ContentBlock::Skill { source, .. }
            | ContentBlock::TextBlob { source, .. } => visit(source)?,
            ContentBlock::Text { .. }
            | ContentBlock::Thinking { .. }
            | ContentBlock::ToolCall { .. } => {}
        }
    }
    Ok(())
}

/// Hashes and bounds written lines. Every record is one line.
struct Encoder<W> {
    writer: W,
    hash: Sha256,
    bytes: u64,
}

impl<W: Write> Encoder<W> {
    fn new(writer: W) -> Self {
        Self {
            writer,
            hash: Sha256::new(),
            bytes: 0,
        }
    }

    fn record(&mut self, record: &Record) -> Result<()> {
        let mut line = serde_json::to_vec(record)?;
        line.push(b'\n');
        if line.len() > MAX_LINE_BYTES {
            return Err(invalid("an export record exceeds its size limit"));
        }
        self.bytes += line.len() as u64;
        if self.bytes > MAX_SESSION_EXPORT_BYTES {
            return Err(exceeds_limit());
        }
        self.writer.write_all(&line)?;
        self.hash.update(&line);
        Ok(())
    }

    /// Write the trailer and return the length and digest of the whole file.
    fn finish(mut self) -> Result<(u64, String)> {
        let body = hex(&self.hash.clone().finalize());
        self.record(&Record::End(EndRecord { sha256: body }))?;
        self.writer.flush()?;
        Ok((self.bytes, hex(&self.hash.finalize())))
    }
}

fn exceeds_limit() -> StoreError {
    invalid(format!(
        "the export exceeds the {} MiB limit",
        MAX_SESSION_EXPORT_BYTES / (1024 * 1024)
    ))
}

/// Reads one bounded line at a time and hashes everything it consumes.
struct Decoder<R> {
    reader: R,
    /// Digest of the preceding records, which the trailer must state.
    body: Sha256,
    /// Digest of every byte, which identifies the file.
    file: Sha256,
    bytes: u64,
    line: Vec<u8>,
    records: u64,
}

impl<R: BufRead> Decoder<R> {
    fn new(reader: R) -> Self {
        Self {
            reader,
            body: Sha256::new(),
            file: Sha256::new(),
            bytes: 0,
            line: Vec::new(),
            records: 0,
        }
    }

    fn next(&mut self) -> Result<Record> {
        self.line.clear();
        let remaining = MAX_SESSION_EXPORT_BYTES.saturating_sub(self.bytes);
        let limit = remaining.min(MAX_LINE_BYTES as u64);
        let read = (&mut self.reader)
            .take(limit + 1)
            .read_until(b'\n', &mut self.line)?;
        if read == 0 {
            return Err(invalid("the export is truncated"));
        }
        if read as u64 > limit {
            return Err(if remaining <= MAX_LINE_BYTES as u64 {
                exceeds_limit()
            } else {
                invalid("an export record exceeds its size limit")
            });
        }
        if self.line.last() != Some(&b'\n') {
            return Err(invalid("the export is truncated"));
        }
        self.bytes += read as u64;
        self.records += 1;
        if self.records == 1 {
            // A newer format may add header fields that the strict header
            // rejects, so the version is read first.
            #[derive(Deserialize)]
            struct Probe<'a> {
                #[serde(rename = "type", borrow)]
                kind: &'a str,
                format_version: u64,
            }
            if let Ok(probe) = serde_json::from_slice::<Probe<'_>>(&self.line)
                && probe.kind == "quip_session"
                && probe.format_version != u64::from(SESSION_EXPORT_VERSION)
            {
                return Err(unsupported_format(probe.format_version));
            }
        }
        // The parser's message can quote the file's own strings, including
        // terminal control characters, so only its category is reported.
        let record: Record = serde_json::from_slice(&self.line).map_err(|error| {
            let reason = match error.classify() {
                serde_json::error::Category::Data => "does not match the export format",
                _ => "is not valid JSON",
            };
            invalid(format!("export record {} {reason}", self.records))
        })?;
        self.file.update(&self.line);
        match &record {
            Record::End(end) => {
                if end.sha256 != hex(&self.body.clone().finalize()) {
                    return Err(invalid("the export checksum does not match its contents"));
                }
            }
            _ => self.body.update(&self.line),
        }
        Ok(record)
    }

    /// Require end of input after the trailer and return the file digest.
    fn finish(mut self) -> Result<String> {
        if !self.reader.fill_buf()?.is_empty() {
            return Err(invalid("data follows the export trailer"));
        }
        Ok(hex(&self.file.finalize()))
    }
}

/// Decodes the chunk records of one attachment while hashing its bytes.
struct BlobChunks<'a, R> {
    decoder: &'a mut Decoder<R>,
    expected: u64,
    offset: u64,
    hash: Sha256,
    buffer: Vec<u8>,
    position: usize,
    error: Option<StoreError>,
}

impl<R: BufRead> BlobChunks<'_, R> {
    fn fill(&mut self) -> Result<()> {
        let Record::BlobChunk(chunk) = self.decoder.next()? else {
            return Err(invalid("an attachment ends before all of its bytes"));
        };
        if chunk.offset != self.offset || chunk.base64.len() > CHUNK_BYTES.div_ceil(3) * 4 {
            return Err(invalid("an attachment chunk has an invalid offset or size"));
        }
        self.buffer.clear();
        STANDARD
            .decode_vec(chunk.base64.as_bytes(), &mut self.buffer)
            .map_err(|_| invalid("an attachment chunk is not valid base64"))?;
        let end = self.offset + self.buffer.len() as u64;
        if self.buffer.is_empty() || end > self.expected {
            return Err(invalid("an attachment chunk has an invalid offset or size"));
        }
        self.hash.update(&self.buffer);
        self.offset = end;
        self.position = 0;
        Ok(())
    }

    /// Consume any bytes the receiver left and check the declared digest.
    fn finish(mut self, sha256: &str) -> Result<()> {
        if let Some(error) = self.error.take() {
            return Err(error);
        }
        let mut sink = [0u8; 8192];
        while self.read(&mut sink)? != 0 {}
        if let Some(error) = self.error.take() {
            return Err(error);
        }
        if hex(&self.hash.finalize()) != sha256 {
            return Err(invalid("an attachment does not match its digest"));
        }
        Ok(())
    }
}

impl<R: BufRead> Read for BlobChunks<'_, R> {
    fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
        if self.position == self.buffer.len() {
            if self.offset == self.expected || self.error.is_some() {
                return Ok(0);
            }
            if let Err(error) = self.fill() {
                let message = error.to_string();
                self.error = Some(error);
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    message,
                ));
            }
        }
        let count = output.len().min(self.buffer.len() - self.position);
        output[..count].copy_from_slice(&self.buffer[self.position..self.position + count]);
        self.position += count;
        Ok(count)
    }
}

/// Receives verified records in envelope order.
trait Visitor {
    fn header(&mut self, header: &Header) -> Result<()>;
    fn branch(&mut self, branch: BranchRecord) -> Result<()>;
    fn node(&mut self, node: NodeRecord) -> Result<()>;
    fn legacy_revision(&mut self, revision: LegacyImportRevision) -> Result<()>;
    fn legacy_entry(&mut self, entry: LegacyEntryRecord) -> Result<()>;
    fn legacy_branch(&mut self, branch: LegacyBranchRecord) -> Result<()>;
    fn foreign_import(&mut self, record: ForeignImportMetadata) -> Result<()>;
    /// Consume an attachment's bytes. The walker verifies their length and digest.
    fn blob(&mut self, reference: &BlobRef, bytes: &mut dyn Read) -> Result<()>;
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Section {
    Branches,
    Nodes,
    LegacyRevisions,
    LegacyEntries,
    LegacyBranches,
    ForeignImports,
    Blobs,
}

/// Parse a complete envelope, enforcing order, counts, limits, references to
/// attachments, and both digests. Returns the header and file digest.
fn walk(reader: impl BufRead, visitor: &mut impl Visitor) -> Result<(Header, String)> {
    let mut decoder = Decoder::new(reader);
    let Record::QuipSession(header) = decoder.next()? else {
        return Err(invalid("the file is not a Quip session export"));
    };
    validate_header(&header)?;
    visitor.header(&header)?;
    let mut seen = Counts::default();
    let mut section = Section::Branches;
    let mut referenced = References {
        limit: header.counts.blobs,
        map: HashMap::new(),
    };
    let advance = |next: Section, section: &mut Section| -> Result<()> {
        if next < *section {
            return Err(invalid("export records are out of order"));
        }
        *section = next;
        Ok(())
    };
    loop {
        let record = decoder.next()?;
        match record {
            Record::QuipSession(_) => return Err(invalid("the export repeats its header")),
            Record::Branch(branch) => {
                advance(Section::Branches, &mut section)?;
                seen.branches += 1;
                if seen.branches > header.counts.branches {
                    return Err(invalid("the export has more branches than it declares"));
                }
                visitor.branch(branch)?;
            }
            Record::Node(node) => {
                advance(Section::Nodes, &mut section)?;
                seen.nodes += 1;
                if seen.nodes > header.counts.nodes {
                    return Err(invalid("the export has more nodes than it declares"));
                }
                payload_blobs(&node.payload, |source| referenced.add(source))?;
                visitor.node(*node)?;
            }
            Record::LegacyRevision(revision) => {
                advance(Section::LegacyRevisions, &mut section)?;
                seen.legacy_revisions += 1;
                if seen.legacy_revisions > header.counts.legacy_revisions {
                    return Err(invalid(
                        "the export has more legacy import revisions than it declares",
                    ));
                }
                referenced.add(&revision.source)?;
                visitor.legacy_revision(*revision)?;
            }
            Record::LegacyEntry(entry) => {
                advance(Section::LegacyEntries, &mut section)?;
                seen.legacy_entries += 1;
                if seen.legacy_entries > header.counts.legacy_entries {
                    return Err(invalid(
                        "the export has more legacy import entries than it declares",
                    ));
                }
                visitor.legacy_entry(entry)?;
            }
            Record::LegacyBranch(branch) => {
                advance(Section::LegacyBranches, &mut section)?;
                seen.legacy_branches += 1;
                if seen.legacy_branches > header.counts.legacy_branches {
                    return Err(invalid(
                        "the export has more legacy import branches than it declares",
                    ));
                }
                visitor.legacy_branch(branch)?;
            }
            Record::ForeignImport(record) => {
                advance(Section::ForeignImports, &mut section)?;
                seen.foreign_imports += 1;
                if seen.foreign_imports > header.counts.foreign_imports {
                    return Err(invalid(
                        "the export has more foreign import records than it declares",
                    ));
                }
                record.validate()?;
                visitor.foreign_import(*record)?;
            }
            Record::Blob(blob) => {
                advance(Section::Blobs, &mut section)?;
                seen.blobs += 1;
                seen.blob_bytes = seen.blob_bytes.saturating_add(blob.byte_length);
                if seen.blobs > header.counts.blobs || seen.blob_bytes > header.counts.blob_bytes {
                    return Err(invalid("the export has more attachments than it declares"));
                }
                match referenced.map.get_mut(&blob.sha256) {
                    Some((length, provided)) if *length == blob.byte_length && !*provided => {
                        *provided = true;
                    }
                    _ => {
                        return Err(invalid(
                            "the export contains an unreferenced or repeated attachment",
                        ));
                    }
                }
                let mut chunks = BlobChunks {
                    decoder: &mut decoder,
                    expected: blob.byte_length,
                    offset: 0,
                    hash: Sha256::new(),
                    buffer: Vec::new(),
                    position: 0,
                    error: None,
                };
                let received = visitor.blob(&blob, &mut chunks);
                let verified = chunks.finish(&blob.sha256);
                verified?;
                received?;
            }
            Record::BlobChunk(_) => {
                return Err(invalid("an attachment chunk has no attachment"));
            }
            Record::End(_) => break,
        }
    }
    if seen != header.counts {
        return Err(invalid(
            "the export is missing records that its header declares",
        ));
    }
    if referenced.map.values().any(|(_, provided)| !provided) {
        return Err(invalid("the export is missing a referenced attachment"));
    }
    let sha256 = decoder.finish()?;
    Ok((header, sha256))
}

/// Digest to (length, provided). Bounded by the declared attachment count.
struct References {
    limit: u64,
    map: HashMap<String, (u64, bool)>,
}

impl References {
    fn add(&mut self, source: &BlobRef) -> Result<()> {
        if !valid_digest(&source.sha256)
            || source.media_type.is_empty()
            || source.media_type.len() > 255
            || source.media_type.chars().any(char::is_control)
        {
            return Err(invalid("an attachment reference is invalid"));
        }
        match self.map.get(&source.sha256) {
            Some((length, _)) if *length != source.byte_length => Err(invalid(
                "two references give different lengths for one attachment",
            )),
            Some(_) => Ok(()),
            None if self.map.len() as u64 >= self.limit => Err(invalid(
                "the export references more attachments than it declares",
            )),
            None => {
                self.map
                    .insert(source.sha256.clone(), (source.byte_length, false));
                Ok(())
            }
        }
    }
}

fn unsupported_format(version: u64) -> StoreError {
    invalid(format!(
        "export format {version} is not supported; this build reads format {SESSION_EXPORT_VERSION}"
    ))
}

fn validate_header(header: &Header) -> Result<()> {
    if header.format_version != SESSION_EXPORT_VERSION {
        return Err(unsupported_format(header.format_version.into()));
    }
    let session = &header.session;
    let counts = &header.counts;
    if header.producer.len() > 256
        || session.name.len() > MAX_NAME_BYTES
        || session.name.chars().any(char::is_control)
        || session.cwd.len() > 16_384
        || session.cwd.contains('\0')
    {
        return Err(invalid("the export header metadata is invalid"));
    }
    if counts.branches == 0
        || counts.branches > MAX_EXPORT_BRANCHES
        || counts.nodes > MAX_EXPORT_NODES
        || counts.blobs > MAX_EXPORT_BLOBS
        || counts.blob_bytes > MAX_SESSION_EXPORT_BYTES
        || counts.legacy_revisions > MAX_EXPORT_LEGACY_REVISIONS
        || counts.legacy_entries > MAX_EXPORT_LEGACY_ENTRIES
        || counts.foreign_imports > MAX_EXPORT_FOREIGN_IMPORTS
        || counts.legacy_branches > counts.branches
        || (counts.legacy_revisions == 0
            && (counts.legacy_entries != 0 || counts.legacy_branches != 0))
    {
        return Err(invalid("the export header declares invalid record counts"));
    }
    sql_integer(header.exported_at)?;
    sql_integer(session.created_at)?;
    sql_integer(session.updated_at)?;
    Ok(())
}

/// Reference checks shared by inspection and import. They mirror the
/// journal's constraints, so a file that passes inspection can only fail to
/// import for reasons outside the file, such as a full disk.
#[derive(Default)]
struct Graph {
    active: Option<BranchId>,
    /// Every declared branch and its head, which must name a declared node.
    branches: HashMap<BranchId, Option<NodeId>>,
    nodes: HashSet<NodeId>,
    revisions: Vec<Revision>,
    conversions: HashSet<(String, u32, u32)>,
    entries: RevisionEntries,
    legacy_branches: HashSet<BranchId>,
    legacy_positions: HashSet<(Revision, u64)>,
}

/// Uniqueness of legacy entry provenance within the revision being read. Entries
/// arrive grouped by revision, so only one revision is held at a time.
#[derive(Default)]
struct RevisionEntries {
    revision: Revision,
    /// Truncated SHA-256 of each source ID; the IDs themselves can be long.
    sources: HashSet<[u8; 16]>,
    lines: HashSet<u64>,
    nodes: HashSet<NodeId>,
}

fn source_key(id: &str) -> [u8; 16] {
    let digest = Sha256::digest(id.as_bytes());
    let mut key = [0u8; 16];
    key.copy_from_slice(&digest[..16]);
    key
}

fn bounded_source_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 1024 && !id.contains('\0')
}

impl Graph {
    fn header(&mut self, header: &Header) {
        self.active = Some(header.session.active_branch);
    }

    fn earlier(&self, id: NodeId) -> Result<()> {
        if self.nodes.contains(&id) {
            Ok(())
        } else {
            Err(invalid(
                "an imported record refers to a node that does not precede it",
            ))
        }
    }

    fn branch(&mut self, record: &BranchRecord) -> Result<()> {
        sql_integer(record.context_revision)?;
        if self.branches.insert(record.id, record.head).is_some() {
            return Err(invalid("the export repeats a branch"));
        }
        Ok(())
    }

    fn node(&mut self, record: &NodeRecord) -> Result<()> {
        import::validate_payload(&record.payload)?;
        sql_integer(record.created_at)?;
        if !self.branches.contains_key(&record.branch) {
            return Err(invalid("an imported node belongs to an undeclared branch"));
        }
        if let Some(parent) = record.parent {
            self.earlier(parent)?;
        }
        match &record.payload {
            NodePayload::ContextEdit { target, .. }
            | NodePayload::ImportedMetadata(ImportedMetadata::Label { target, .. })
            | NodePayload::Compaction {
                first_kept: Some(target),
                ..
            } => self.earlier(*target)?,
            _ => {}
        }
        if !self.nodes.insert(record.id) {
            return Err(invalid("the export repeats a node"));
        }
        Ok(())
    }

    fn known_revision(&self, revision: Revision) -> bool {
        self.revisions.binary_search(&revision).is_ok()
    }

    fn legacy_revision(&mut self, revision: &LegacyImportRevision) -> Result<()> {
        if revision.revision == 0
            || self
                .revisions
                .last()
                .is_some_and(|last| *last >= revision.revision)
            || revision.format_version == 0
            || revision.source.media_type != "application/x-ndjson"
            || !bounded_source_id(&revision.original_session_id)
            || !self.branches.contains_key(&revision.reopened_branch)
            || revision
                .reopened_head
                .is_some_and(|head| !self.nodes.contains(&head))
            || !self.conversions.insert((
                revision.source.sha256.clone(),
                revision.format_version,
                revision.converter_version,
            ))
        {
            return Err(invalid("an imported legacy revision is invalid"));
        }
        sql_integer(revision.revision)?;
        self.revisions.push(revision.revision);
        Ok(())
    }

    fn legacy_entry(&mut self, entry: &LegacyEntryRecord) -> Result<()> {
        if !self.known_revision(entry.revision)
            || entry.revision < self.entries.revision
            || !bounded_source_id(&entry.source_id)
            || entry
                .source_parent_id
                .as_deref()
                .is_some_and(|id| !bounded_source_id(id))
            || entry.source_line < 2
            || !valid_digest(&entry.source_sha256)
        {
            return Err(invalid("an imported legacy entry is invalid"));
        }
        sql_integer(entry.source_line)?;
        if !self.nodes.contains(&entry.node) {
            return Err(invalid("an imported legacy entry refers to a missing node"));
        }
        if entry.revision > self.entries.revision {
            self.entries = RevisionEntries {
                revision: entry.revision,
                ..RevisionEntries::default()
            };
        }
        let entries = &mut self.entries;
        // A source parent is recorded before its children in the same revision.
        if entry
            .source_parent_id
            .as_deref()
            .is_some_and(|parent| !entries.sources.contains(&source_key(parent)))
            || !entries.sources.insert(source_key(&entry.source_id))
            || !entries.lines.insert(entry.source_line)
            || !entries.nodes.insert(entry.node)
        {
            return Err(invalid(
                "an imported legacy entry repeats or misses its provenance",
            ));
        }
        Ok(())
    }

    fn legacy_branch(&mut self, record: &LegacyBranchRecord) -> Result<()> {
        if !self.known_revision(record.revision) {
            return Err(invalid("an imported legacy branch has no revision"));
        }
        sql_integer(record.position)?;
        if !self.branches.contains_key(&record.branch)
            || record
                .imported_head
                .is_some_and(|head| !self.nodes.contains(&head))
        {
            return Err(invalid(
                "an imported legacy branch refers to missing history",
            ));
        }
        if !self.legacy_branches.insert(record.branch)
            || !self
                .legacy_positions
                .insert((record.revision, record.position))
        {
            return Err(invalid("an imported legacy branch is repeated"));
        }
        Ok(())
    }

    fn finish(&self) -> Result<()> {
        let active = self
            .active
            .is_some_and(|active| self.branches.contains_key(&active));
        if !active
            || self
                .branches
                .values()
                .flatten()
                .any(|head| !self.nodes.contains(head))
        {
            return Err(invalid("the export's branches do not match its history"));
        }
        Ok(())
    }
}

#[derive(Default)]
struct Inspector {
    graph: Graph,
    has_antigravity: bool,
}

impl Visitor for Inspector {
    fn header(&mut self, header: &Header) -> Result<()> {
        self.graph.header(header);
        Ok(())
    }
    fn branch(&mut self, branch: BranchRecord) -> Result<()> {
        self.graph.branch(&branch)
    }
    fn node(&mut self, node: NodeRecord) -> Result<()> {
        self.graph.node(&node)
    }
    fn legacy_revision(&mut self, revision: LegacyImportRevision) -> Result<()> {
        self.graph.legacy_revision(&revision)
    }
    fn legacy_entry(&mut self, entry: LegacyEntryRecord) -> Result<()> {
        self.graph.legacy_entry(&entry)
    }
    fn legacy_branch(&mut self, branch: LegacyBranchRecord) -> Result<()> {
        self.graph.legacy_branch(&branch)
    }
    fn foreign_import(&mut self, record: ForeignImportMetadata) -> Result<()> {
        self.has_antigravity |= record.format == ExternalAgent::Antigravity;
        Ok(())
    }
    fn blob(&mut self, _: &BlobRef, bytes: &mut dyn Read) -> Result<()> {
        std::io::copy(bytes, &mut std::io::sink())?;
        Ok(())
    }
}

/// Verify a native export completely without writing anything: its order,
/// counts, limits, digests, and every reference between its records. The
/// import repeats these checks while it writes.
pub fn inspect_session_export(reader: impl BufRead) -> Result<InspectedSessionExport> {
    let mut inspector = Inspector::default();
    let (header, sha256) = walk(reader, &mut inspector)?;
    inspector.graph.finish()?;
    Ok(InspectedSessionExport {
        sha256,
        format_version: header.format_version,
        original_session_id: header.session.id,
        name: header.session.name,
        cwd: header.session.cwd,
        created_at: header.session.created_at,
        updated_at: header.session.updated_at,
        branches: header.counts.branches,
        nodes: header.counts.nodes,
        blobs: header.counts.blobs,
        has_antigravity: inspector.has_antigravity,
    })
}

/// Whether the first line of a file is a native export header. A cheap check
/// for routing; `inspect_session_export` performs the actual verification.
pub fn is_session_export_header(line: &[u8]) -> bool {
    #[derive(Deserialize)]
    struct Probe<'a> {
        #[serde(rename = "type", borrow)]
        kind: &'a str,
    }
    serde_json::from_slice::<Probe<'_>>(line).is_ok_and(|probe| probe.kind == "quip_session")
}
