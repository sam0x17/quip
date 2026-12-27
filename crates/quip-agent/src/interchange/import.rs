//! Converting a foreign transcript into prepared Quip nodes for an import.
//!
//! The prepared chain is linear: the start notice, the source's own latest
//! summary as a `Compaction` node (when there is one), the converted
//! history, and the end notice. Conversion guarantees that the nodes are
//! inert and project cleanly:
//!
//! - Call ids become `imp_<id>`, or `imp_h<16 hex>` when the source id does
//!   not fit `[A-Za-z0-9_-]{1,120}`. A repeated id gets a `-2`, `-3`, …
//!   suffix.
//! - Every call gets a result. A call the source recorded no result for gets
//!   a synthetic one saying Quip did not run it, because a trailing call
//!   without a result would otherwise be executed.
//! - A result without a pending call becomes assistant text after the group.
//! - Tool output over 16 KiB or 2,000 lines is kept as a bounded head and
//!   tail with the full text in a `Resource` blob, and so is a tool-call
//!   argument string over 64 KiB. When the calls of one message are still
//!   too large for a journal record together, their longest strings are
//!   bounded further, so every node fits one record.
//! - Known secret values and token shapes are redacted from all text,
//!   Claude Code's tool-result sidecars included.
//!
//! Counts of everything changed are reported; none of them hold source text.

mod antigravity;
pub use antigravity::prepare_antigravity;

use super::ir::PriorSummaryIr;
use crate::{
    context::{
        IssueKind,
        notices::{
            IMPORT_BOUNDARY_KIND, IMPORT_END_NOTICE, import_start_notice, neutralize_notice_lines,
            notice_file_name, notice_hash, with_import_notices,
        },
        project_native,
        stored::{admit_image, text_or_blob},
    },
    secrets::KnownSecrets,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use quip_external_session::{
    claude::read as claude,
    codex::read as codex,
    lines::{IndexedPrompt, SourceLine},
};
use quip_store::{BlobStore, StoreError};
use quip_types::*;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

/// The version of this conversion. The import ledger records it, so a
/// changed conversion of the same bytes is a new revision, not a repeat.
pub const CONVERTER_VERSION: u32 = 1;

/// The description of a Claude Code tool-result sidecar attached to its
/// result.
pub const SIDECAR_DESCRIPTION: &str =
    "Full tool output saved by Claude Code; use read with this blob reference and offset/limit.";

/// Imported tool output longer than this many bytes is bounded.
pub const MAX_INLINE_OUTPUT_BYTES: usize = 16 * 1024;

/// Imported tool output with more lines than this is bounded.
pub const MAX_INLINE_OUTPUT_LINES: usize = 2_000;

/// An imported tool-call argument string longer than this many bytes keeps
/// a head and tail within [`MAX_INLINE_OUTPUT_BYTES`]; the full value is in
/// a `Resource` blob next to the call.
pub const MAX_INLINE_ARGUMENT_BYTES: usize = 64 * 1024;

/// The description of a bounded argument's full value.
pub const ARGUMENT_DESCRIPTION: &str = "Full value of a long imported tool-call argument; use read with this blob reference and offset/limit.";

/// When one message's calls are too large for a journal record together,
/// their argument strings over this many bytes are bounded to it, longest
/// first, until the message fits.
const MIN_BOUNDED_ARGUMENT_BYTES: usize = 2 * 1024;

/// The longest imported title in bytes, the most a chat name holds.
pub const MAX_TITLE_BYTES: usize = 1024;

/// The `CustomMessage` kind of a Codex goal auto-continue.
pub const GOAL_CONTINUE_KIND: &str = "codex.goal_continue";
/// The name a recorded call without one gets: a call needs a name to be
/// valid, and one invalid node would make the whole import read-only.
pub const UNNAMED_TOOL: &str = "unnamed_tool";

fn tool_name(name: &str) -> String {
    if name.trim().is_empty() {
        UNNAMED_TOOL.to_owned()
    } else {
        name.to_owned()
    }
}

/// Where an import comes from, as the notices name it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportSource {
    pub agent: ExternalAgent,
    /// The file's basename; full paths stay on the client.
    pub file_name: String,
    /// SHA-256 of the file's bytes, lowercase hex.
    pub sha256: String,
}

/// Inputs that are not part of the transcript.
#[derive(Clone, Debug)]
pub struct ImportOptions<'a> {
    pub secrets: &'a KnownSecrets,
    /// The time used for nodes whose source has no timestamp.
    pub now: TimestampMs,
    /// The largest decoded image accepted.
    pub max_image_bytes: usize,
    /// Claude Code tool-result sidecars already in the blob store, by id.
    /// [`ImportOptions::store_sidecar`] redacts a sidecar before storing it.
    pub sidecars: BTreeMap<String, BlobRef>,
    /// Sidecars in which a known secret value or token shape was replaced.
    pub sidecar_redactions: u32,
}

impl<'a> ImportOptions<'a> {
    pub fn new(secrets: &'a KnownSecrets, now: TimestampMs) -> Self {
        Self {
            secrets,
            now,
            max_image_bytes: quip_models::StreamLimits::default().image_bytes,
            sidecars: BTreeMap::new(),
            sidecar_redactions: 0,
        }
    }

    /// Redacts a Claude Code tool-result sidecar as the transcript's own
    /// text is redacted, then stores it for the result that names it. The
    /// model can read a sidecar and a Quip export carries it, so its raw
    /// bytes are never stored. A sidecar holds text: bytes that are not
    /// UTF-8 become U+FFFD.
    pub fn store_sidecar(
        &mut self,
        blobs: &BlobStore,
        id: String,
        bytes: &[u8],
    ) -> Result<BlobRef, StoreError> {
        let text = String::from_utf8_lossy(bytes);
        let redacted = self.secrets.redact(&text);
        if matches!(redacted, std::borrow::Cow::Owned(_)) {
            self.sidecar_redactions = self.sidecar_redactions.saturating_add(1);
        }
        let stored = blobs.put(redacted.as_bytes(), "text/plain", redacted.len() as u64)?;
        self.sidecars.insert(id, stored.clone());
        Ok(stored)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ImportError {
    #[error("could not store imported content: {0}")]
    Store(#[from] StoreError),
    #[error("could not check the converted nodes: {0}")]
    Projection(#[from] crate::context::ProjectionError),
}

/// What a prepared entry stands for in the import ledger.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryRole {
    /// Converted from source lines.
    Source,
    /// Written by Quip to keep the history inert: a result for a call the
    /// source recorded none for, or the source's summary as a checkpoint.
    Synthetic,
    /// A boundary notice.
    Notice,
}

/// One prepared node, parent first.
#[derive(Clone, Debug, PartialEq)]
pub struct PreparedForeignEntry {
    /// The source entry's id: a Claude `uuid`, or `line:<n>` for Codex.
    pub source_key: Option<String>,
    /// The source lines this node was made from, with their hashes.
    pub source_lines: Vec<SourceLine>,
    pub role: EntryRole,
    /// Codex tool namespaces and similar facts that are not part of the
    /// payload.
    pub provenance: Option<Value>,
    pub id: NodeId,
    pub parent: Option<NodeId>,
    pub created_at: TimestampMs,
    pub payload: NodePayload,
}

impl PreparedForeignEntry {
    /// Placement is assigned by the import transaction.
    pub fn into_node(self, session_id: SessionId, branch_id: BranchId) -> ConversationNode {
        ConversationNode {
            step_ms: None,
            id: self.id,
            session_id,
            branch_id,
            parent: self.parent,
            payload: self.payload,
            created_at: self.created_at,
        }
    }
}

/// Counts of what conversion changed or dropped.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ImportFindings {
    pub synthetic_results: u32,
    pub orphan_results: u32,
    pub duplicate_call_ids: u32,
    pub rewritten_call_ids: u32,
    pub lossy_arguments: u32,
    /// Argument strings kept as a head and tail, with the full value in a
    /// blob.
    pub bounded_arguments: u32,
    pub bounded_outputs: u32,
    pub harness_blocks: u32,
    pub empty_thinking: u32,
    pub redacted_thinking: u32,
    pub unsupported_blocks: u32,
    pub rejected_images: u32,
    pub notes: u32,
}

/// A converted import, ready for its transaction.
#[derive(Clone, Debug)]
pub struct PreparedForeign {
    pub source: ImportSource,
    pub title: Option<String>,
    pub source_cwd: Option<String>,
    pub entries: Vec<PreparedForeignEntry>,
    /// The end notice: the imported head.
    pub head: NodeId,
    /// The source's own summary, as the fit planner sees it.
    pub prior: Option<PriorSummaryIr>,
    pub goals: Vec<String>,
    /// Prompts before the source's latest compaction and before the
    /// materialization window, oldest first.
    pub indexed: Vec<IndexedPrompt>,
    pub findings: ImportFindings,
    /// Problems the native projector found; any makes the import read-only.
    pub issue_counts: BTreeMap<IssueKind, usize>,
    /// Texts, arguments and sidecars in which a known secret value or token
    /// shape was replaced.
    pub redactions: u32,
    /// Sidecars attached to a result, by id.
    pub attached_sidecars: BTreeSet<String>,
}

impl PreparedForeign {
    pub fn read_only(&self) -> bool {
        !self.issue_counts.is_empty()
    }

    /// The start notice's text.
    pub fn start_notice(&self) -> Option<&str> {
        self.entries.first().and_then(|entry| match &entry.payload {
            NodePayload::CustomMessage { content, .. } => match content.first() {
                Some(ContentBlock::Text { text, .. }) => Some(text.as_str()),
                _ => None,
            },
            _ => None,
        })
    }
}

/// Prepares a read Claude Code transcript.
pub fn prepare_claude(
    transcript: &claude::Transcript,
    source: ImportSource,
    blobs: &BlobStore,
    options: &ImportOptions<'_>,
) -> Result<PreparedForeign, ImportError> {
    let mut builder = Builder::new(source, blobs, options);
    let mut last_model: Option<String> = None;
    for entry in &transcript.entries {
        let origin = Origin {
            key: Some(entry.uuid.clone()),
            lines: entry.lines.clone(),
            at: entry.timestamp_ms,
            provenance: None,
        };
        match &entry.body {
            claude::Body::User { blocks, .. } => builder.claude_user(blocks, &origin)?,
            claude::Body::Assistant { model, blocks, .. } => {
                if let Some(model) = model
                    && last_model.as_ref() != Some(model)
                    && model != "<synthetic>"
                {
                    last_model = Some(model.clone());
                    builder.push(
                        Draft::Meta(ImportedMetadata::Model {
                            provider: "anthropic".into(),
                            model: model.clone(),
                        }),
                        &origin,
                    );
                }
                builder.claude_assistant(blocks, model.clone(), &origin)?;
            }
        }
    }
    let prior = transcript.prior.as_ref().map(|prior| PriorSummaryIr {
        text: prior.text.clone(),
        at: timestamp(prior.timestamp_ms),
        author: ExternalAgent::ClaudeCode.display_name().into(),
    });
    let prior_lines = transcript
        .prior
        .as_ref()
        .map(|prior| vec![prior.line.clone()])
        .unwrap_or_default();
    let mut indexed = transcript.compacted.clone();
    indexed.extend(transcript.unmaterialized.iter().cloned());
    builder.finish(Finish {
        title: transcript.title.clone(),
        cwd: transcript.cwd.clone(),
        prior,
        prior_lines,
        goals: Vec::new(),
        indexed,
    })
}

/// Prepares a read Codex rollout.
pub fn prepare_codex(
    rollout: &codex::Rollout,
    source: ImportSource,
    blobs: &BlobStore,
    options: &ImportOptions<'_>,
) -> Result<PreparedForeign, ImportError> {
    let mut builder = Builder::new(source, blobs, options);
    let provider = rollout
        .meta
        .model_provider
        .clone()
        .unwrap_or_else(|| "openai".into());
    for item in &rollout.items {
        let origin = Origin {
            key: Some(format!("line:{}", item.line.number)),
            lines: vec![item.line.clone()],
            at: item.timestamp_ms,
            provenance: None,
        };
        match &item.kind {
            codex::ItemKind::Prompt {
                text, image_urls, ..
            } => {
                let mut blocks = Vec::new();
                if !text.is_empty() {
                    blocks.push(builder.text_block(text)?);
                }
                for url in image_urls {
                    blocks.push(builder.data_url_image(url)?);
                }
                builder.push(Draft::User(blocks), &origin);
            }
            codex::ItemKind::GoalContinue { text } => {
                builder.findings.notes += 1;
                let text = builder.redact(text);
                builder.push(
                    Draft::Custom {
                        kind: GOAL_CONTINUE_KIND,
                        text: format!("[Codex continued toward its goal automatically] {text}"),
                    },
                    &origin,
                );
            }
            codex::ItemKind::Assistant { text, .. } => {
                let block = builder.text_block(text)?;
                builder.assistant_blocks(vec![block], None, &origin);
            }
            codex::ItemKind::AgentMessage { author, text } => {
                let block = builder.text_block(&format!("[message from agent {author}] {text}"))?;
                builder.assistant_blocks(vec![block], None, &origin);
            }
            codex::ItemKind::Reasoning { text } => {
                let text = builder.redact(text);
                builder.assistant_blocks(vec![ContentBlock::thinking(text)], None, &origin);
            }
            codex::ItemKind::FunctionCall {
                call_id,
                name,
                namespace,
                arguments,
            } => {
                let arguments = match serde_json::from_str::<Value>(arguments) {
                    Ok(Value::Object(object)) => Value::Object(object),
                    _ => {
                        builder.findings.lossy_arguments += 1;
                        json!({"_raw": arguments})
                    }
                };
                builder.call(call_id, name, arguments, namespace.as_deref(), &origin)?;
            }
            codex::ItemKind::CustomToolCall {
                call_id,
                name,
                input,
            } => builder.call(call_id, name, json!({"input": input}), None, &origin)?,
            codex::ItemKind::LocalShellCall { call_id, action } => {
                let call_id = call_id
                    .clone()
                    .unwrap_or_else(|| format!("line{}", item.line.number));
                let arguments = match action {
                    Value::Object(_) => action.clone(),
                    other => json!({"action": other}),
                };
                builder.call(&call_id, "local_shell", arguments, None, &origin)?;
            }
            codex::ItemKind::ToolOutput { call_id, parts, .. } => {
                let mut text = String::new();
                let mut images = Vec::new();
                for part in parts {
                    match part {
                        codex::OutputPart::Text(part) => {
                            if !text.is_empty() {
                                text.push('\n');
                            }
                            text.push_str(part);
                        }
                        codex::OutputPart::Image { url } => {
                            images.push(builder.data_url_image(url)?)
                        }
                        codex::OutputPart::Unsupported { .. } => {
                            builder.findings.unsupported_blocks += 1
                        }
                    }
                }
                let mut blocks = builder.output_blocks(&text)?;
                blocks.extend(images);
                builder.push(
                    Draft::Result {
                        call_id: call_id.clone(),
                        blocks,
                    },
                    &origin,
                );
            }
            codex::ItemKind::Note { text } => {
                builder.findings.notes += 1;
                let block = builder.text_block(text)?;
                builder.assistant_blocks(vec![block], None, &origin);
            }
            codex::ItemKind::Model { model, effort } => {
                if let Some(model) = model {
                    builder.push(
                        Draft::Meta(ImportedMetadata::Model {
                            provider: provider.clone(),
                            model: model.clone(),
                        }),
                        &origin,
                    );
                }
                if let Some(level) = effort {
                    builder.push(
                        Draft::Meta(ImportedMetadata::Reasoning {
                            level: level.clone(),
                        }),
                        &origin,
                    );
                }
            }
            codex::ItemKind::Usage(usage) => builder.push(
                Draft::Meta(ImportedMetadata::Usage(TokenUsage {
                    input: usage.input_tokens.saturating_sub(usage.cached_input_tokens),
                    output: usage.output_tokens,
                    cache_read: usage.cached_input_tokens,
                    cache_write: 0,
                    generation: None,
                })),
                &origin,
            ),
            codex::ItemKind::Aborted { .. } => builder.push(
                Draft::Meta(ImportedMetadata::Custom {
                    kind: "codex.turn_aborted".into(),
                }),
                &origin,
            ),
        }
    }
    let prior = rollout.prior.as_ref().map(|prior| PriorSummaryIr {
        text: prior.text.clone(),
        at: timestamp(prior.timestamp_ms),
        author: ExternalAgent::Codex.display_name().into(),
    });
    let prior_lines = rollout
        .prior
        .as_ref()
        .map(|prior| vec![prior.line.clone()])
        .unwrap_or_default();
    let mut indexed = rollout.compacted.clone();
    indexed.extend(rollout.unmaterialized.iter().cloned());
    builder.finish(Finish {
        title: None,
        cwd: rollout.meta.cwd.clone(),
        prior,
        prior_lines,
        goals: rollout.goals.clone(),
        indexed,
    })
}

/// The label put before a source's own summary in its checkpoint.
pub fn prior_label(prior: &PriorSummaryIr) -> String {
    match prior.at {
        Some(at) => format!(
            "Earlier summary written by {} on {}:",
            prior.author,
            super::extractive::format_date(at)
        ),
        None => format!("Earlier summary written by {}:", prior.author),
    }
}

/// `imp_<id>` when the id is safe for every provider, else a hash.
pub fn import_call_id(id: &str) -> (String, bool) {
    let safe = !id.is_empty()
        && id.len() <= 120
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-');
    if safe {
        (format!("imp_{id}"), false)
    } else {
        let digest = Sha256::digest(id.as_bytes());
        let hex: String = digest[..8]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        (format!("imp_h{hex}"), true)
    }
}

fn timestamp(ms: Option<i64>) -> Option<TimestampMs> {
    ms.and_then(|ms| u64::try_from(ms).ok())
}

#[derive(Clone, Debug)]
struct Origin {
    key: Option<String>,
    lines: Vec<SourceLine>,
    at: Option<i64>,
    provenance: Option<Value>,
}

#[derive(Debug)]
enum Draft {
    User(Vec<ContentBlock>),
    Assistant {
        blocks: Vec<ContentBlock>,
        model: Option<String>,
    },
    Result {
        call_id: String,
        blocks: Vec<ContentBlock>,
    },
    Custom {
        kind: &'static str,
        text: String,
    },
    Meta(ImportedMetadata),
}

struct Finish {
    title: Option<String>,
    cwd: Option<String>,
    prior: Option<PriorSummaryIr>,
    prior_lines: Vec<SourceLine>,
    goals: Vec<String>,
    indexed: Vec<IndexedPrompt>,
}

struct Builder<'a> {
    source: ImportSource,
    blobs: &'a BlobStore,
    options: &'a ImportOptions<'a>,
    drafts: Vec<(Draft, Origin)>,
    findings: ImportFindings,
    redactions: std::cell::Cell<u32>,
    attached: BTreeSet<String>,
}

/// A pending call of the open tool group: the source id and the Quip id.
struct Pending {
    source: String,
    id: String,
}

impl<'a> Builder<'a> {
    fn new(source: ImportSource, blobs: &'a BlobStore, options: &'a ImportOptions<'a>) -> Self {
        Self {
            source,
            blobs,
            options,
            drafts: Vec::new(),
            findings: ImportFindings::default(),
            redactions: std::cell::Cell::new(options.sidecar_redactions),
            attached: BTreeSet::new(),
        }
    }

    fn push(&mut self, draft: Draft, origin: &Origin) {
        self.drafts.push((draft, origin.clone()));
    }

    fn redact(&self, text: &str) -> String {
        match self.options.secrets.redact(text) {
            std::borrow::Cow::Borrowed(text) => text.to_owned(),
            std::borrow::Cow::Owned(text) => {
                self.redactions.set(self.redactions.get().saturating_add(1));
                text
            }
        }
    }

    fn redact_arguments(&self, value: &Value) -> Value {
        let redacted = redact_value(value, self.options.secrets);
        if redacted != *value {
            self.redactions.set(self.redactions.get().saturating_add(1));
        }
        redacted
    }

    /// Prompt or assistant text: inline up to the preview limit, else a
    /// text blob with a preview, as the legacy session importer stores long text.
    fn text_block(&self, text: &str) -> Result<ContentBlock, ImportError> {
        Ok(text_or_blob(
            self.blobs,
            &self.redact(text),
            TextBlobKind::Text,
        )?)
    }

    /// Tool output, bounded when it is long.
    fn output_blocks(&mut self, text: &str) -> Result<Vec<ContentBlock>, ImportError> {
        let text = self.redact(text);
        let lines = text.lines().count();
        if text.len() <= MAX_INLINE_OUTPUT_BYTES && lines <= MAX_INLINE_OUTPUT_LINES {
            return Ok(vec![ContentBlock::text(text)]);
        }
        self.findings.bounded_outputs += 1;
        let source = self
            .blobs
            .put(text.as_bytes(), "text/plain", text.len() as u64)?;
        Ok(vec![
            ContentBlock::text(bounded_text(&text)),
            ContentBlock::Resource {
                source,
                description: "Full imported tool output; use read with this blob reference and \
                              offset/limit for more lines."
                    .into(),
            },
        ])
    }

    /// Admits an image as the legacy session importer does; a rejected one leaves a
    /// placeholder instead of failing the import.
    fn image(&mut self, media_type: &str, data: &str) -> Result<ContentBlock, ImportError> {
        match admit_image(self.blobs, media_type, data, self.options.max_image_bytes)? {
            Ok(block) => Ok(block),
            Err(_) => {
                self.findings.rejected_images += 1;
                Ok(ContentBlock::text("[An image was not imported.]"))
            }
        }
    }

    fn data_url_image(&mut self, url: &str) -> Result<ContentBlock, ImportError> {
        let parsed = url
            .strip_prefix("data:")
            .and_then(|rest| rest.split_once(";base64,"));
        match parsed {
            Some((media_type, data)) => self.image(media_type, data),
            None => {
                self.findings.rejected_images += 1;
                Ok(ContentBlock::text("[An image was not imported.]"))
            }
        }
    }

    fn image_source(&mut self, source: &claude::ImageSource) -> Result<ContentBlock, ImportError> {
        match source {
            claude::ImageSource::Base64 { media_type, data } => self.image(media_type, data),
            _ => {
                self.findings.rejected_images += 1;
                Ok(ContentBlock::text("[An image was not imported.]"))
            }
        }
    }

    fn claude_user(
        &mut self,
        blocks: &[claude::UserBlock],
        origin: &Origin,
    ) -> Result<(), ImportError> {
        let mut user = Vec::new();
        for block in blocks {
            match block {
                claude::UserBlock::Text(text) => {
                    if quip_external_session::claude::is_harness_text(text) {
                        self.findings.harness_blocks += 1;
                    } else if !text.trim().is_empty() {
                        user.push(self.text_block(text)?);
                    }
                }
                claude::UserBlock::Image(source) => user.push(self.image_source(source)?),
                claude::UserBlock::Document(source) => match source {
                    claude::ImageSource::Base64 { media_type, data }
                        if media_type == "application/pdf" =>
                    {
                        match STANDARD.decode(data) {
                            Ok(bytes) if bytes.starts_with(b"%PDF") => {
                                let source = self.blobs.put(
                                    bytes.as_slice(),
                                    "application/pdf",
                                    bytes.len() as u64,
                                )?;
                                user.push(ContentBlock::Resource {
                                    source,
                                    description: "PDF from Claude Code".into(),
                                });
                            }
                            _ => {
                                self.findings.unsupported_blocks += 1;
                                user.push(ContentBlock::text("[A document was not imported.]"));
                            }
                        }
                    }
                    _ => {
                        self.findings.unsupported_blocks += 1;
                        user.push(ContentBlock::text("[A document was not imported.]"));
                    }
                },
                claude::UserBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                } => {
                    let mut text = String::new();
                    let mut images = Vec::new();
                    for part in content {
                        match part {
                            claude::ResultBlock::Text(part) => {
                                if !text.is_empty() {
                                    text.push('\n');
                                }
                                text.push_str(part);
                            }
                            claude::ResultBlock::Image(source) => {
                                images.push(self.image_source(source)?)
                            }
                            claude::ResultBlock::Unsupported { .. } => {
                                self.findings.unsupported_blocks += 1
                            }
                        }
                    }
                    let sidecar = quip_external_session::claude::sidecars::result_ids(
                        Some(tool_use_id),
                        &text,
                    )
                    .into_iter()
                    .find_map(|id| {
                        let source = self.options.sidecars.get(&id)?.clone();
                        Some((id, source))
                    });
                    if *is_error {
                        text = format!("Tool reported an error:\n{text}");
                    }
                    let mut blocks = self.output_blocks(&text)?;
                    if let Some((id, source)) = sidecar {
                        self.attached.insert(id);
                        blocks.push(ContentBlock::Resource {
                            source,
                            description: SIDECAR_DESCRIPTION.into(),
                        });
                    }
                    blocks.extend(images);
                    self.push(
                        Draft::Result {
                            call_id: tool_use_id.clone(),
                            blocks,
                        },
                        origin,
                    );
                }
                claude::UserBlock::Unsupported { .. } => self.findings.unsupported_blocks += 1,
            }
        }
        if !user.is_empty() {
            self.push(Draft::User(user), origin);
        }
        Ok(())
    }

    fn claude_assistant(
        &mut self,
        blocks: &[claude::AssistantBlock],
        model: Option<String>,
        origin: &Origin,
    ) -> Result<(), ImportError> {
        let mut content = Vec::new();
        for block in blocks {
            match block {
                claude::AssistantBlock::Text(text) => {
                    if !text.is_empty() {
                        content.push(self.text_block(text)?);
                    }
                }
                claude::AssistantBlock::Thinking(text) => {
                    if text.trim().is_empty() {
                        self.findings.empty_thinking += 1;
                    } else {
                        content.push(ContentBlock::thinking(self.redact(text)));
                    }
                }
                claude::AssistantBlock::RedactedThinking => self.findings.redacted_thinking += 1,
                claude::AssistantBlock::ToolUse { id, name, input } => {
                    let input = match input {
                        Value::Object(_) => input.clone(),
                        other => {
                            self.findings.lossy_arguments += 1;
                            json!({"_raw": other})
                        }
                    };
                    let (arguments, resources) = self.call_arguments(&input)?;
                    content.push(ContentBlock::ToolCall {
                        call_id: id.clone(),
                        name: tool_name(name),
                        arguments,
                        item: None,
                    });
                    content.extend(resources);
                }
                claude::AssistantBlock::ServerTool { name, input } => {
                    self.findings.notes += 1;
                    let note = match input.get("query").and_then(Value::as_str) {
                        Some(query) => format!("[{name}: {}]", self.redact(query)),
                        None => format!("[{name}]"),
                    };
                    content.push(ContentBlock::text(note));
                }
                claude::AssistantBlock::Unsupported { .. } => self.findings.unsupported_blocks += 1,
            }
        }
        if !content.is_empty() {
            self.push(
                Draft::Assistant {
                    blocks: content,
                    model,
                },
                origin,
            );
        }
        Ok(())
    }

    /// The last draft when it is an assistant message, looking past metadata,
    /// which projects to nothing and so never splits a message.
    fn open_assistant(&self) -> Option<usize> {
        self.drafts
            .iter()
            .rposition(|(draft, _)| !matches!(draft, Draft::Meta(_)))
            .filter(|&index| matches!(self.drafts[index].0, Draft::Assistant { .. }))
    }

    /// Appends assistant blocks to the previous assistant draft when no
    /// other message came between them; a pending call stays in the same
    /// message.
    fn assistant_blocks(
        &mut self,
        blocks: Vec<ContentBlock>,
        model: Option<String>,
        origin: &Origin,
    ) {
        match self.open_assistant() {
            Some(index) => {
                let (draft, previous) = &mut self.drafts[index];
                if let Draft::Assistant {
                    blocks: existing, ..
                } = draft
                {
                    existing.extend(blocks);
                }
                previous.lines.extend(origin.lines.iter().cloned());
            }
            None => self.push(Draft::Assistant { blocks, model }, origin),
        }
    }

    /// Adds a call to the open assistant draft. A Codex namespace is kept in
    /// the entry's provenance, keyed by the source call id.
    fn call(
        &mut self,
        call_id: &str,
        name: &str,
        arguments: Value,
        namespace: Option<&str>,
        origin: &Origin,
    ) -> Result<(), ImportError> {
        let (arguments, resources) = self.call_arguments(&arguments)?;
        let mut blocks = vec![ContentBlock::ToolCall {
            call_id: call_id.to_owned(),
            name: tool_name(name),
            arguments,
            item: None,
        }];
        blocks.extend(resources);
        self.assistant_blocks(blocks, None, origin);
        if let Some(namespace) = namespace
            && let Some(index) = self.open_assistant()
        {
            let provenance = self.drafts[index]
                .1
                .provenance
                .get_or_insert_with(|| json!({"namespaces": {}}));
            provenance["namespaces"][call_id] = json!(namespace);
        }
        Ok(())
    }

    /// A call's arguments, redacted, with every string over
    /// [`MAX_INLINE_ARGUMENT_BYTES`] bounded. Returns the `Resource` blocks
    /// holding the full values, for the call's message.
    fn call_arguments(&mut self, value: &Value) -> Result<(Value, Vec<ContentBlock>), ImportError> {
        let mut arguments = self.redact_arguments(value);
        let mut resources = Vec::new();
        let mut long = Vec::new();
        string_pointers(
            &arguments,
            String::new(),
            MAX_INLINE_ARGUMENT_BYTES,
            &mut long,
        );
        for (_, pointer) in long {
            if let Some(Value::String(text)) = arguments.pointer_mut(&pointer) {
                resources.push(self.bound_argument(text, MAX_INLINE_OUTPUT_BYTES)?);
            }
        }
        Ok((arguments, resources))
    }

    /// Moves an argument string's full value to a text blob and keeps its
    /// head and tail within `cap` bytes.
    fn bound_argument(
        &mut self,
        text: &mut String,
        cap: usize,
    ) -> Result<ContentBlock, ImportError> {
        let source = self
            .blobs
            .put(text.as_bytes(), "text/plain", text.len() as u64)?;
        *text = bounded(text, cap, "the imported argument");
        self.findings.bounded_arguments += 1;
        Ok(ContentBlock::Resource {
            source,
            description: ARGUMENT_DESCRIPTION.into(),
        })
    }

    /// Keeps an assistant message within one journal record: when its calls
    /// are too large together, their longest argument strings are bounded
    /// to [`MIN_BOUNDED_ARGUMENT_BYTES`] until it fits. Anything still too
    /// large is refused by the import's checks before it is committed.
    fn fit_record(&mut self, payload: &mut NodePayload) -> Result<(), ImportError> {
        let NodePayload::Message(message) = &*payload else {
            return Ok(());
        };
        if message.role != Role::Assistant
            || !message
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::ToolCall { .. }))
        {
            return Ok(());
        }
        let limit = quip_store::MAX_FOREIGN_PAYLOAD_BYTES;
        let Some(mut size) = serialized_len(&*payload, usize::MAX) else {
            return Ok(());
        };
        if size <= limit {
            return Ok(());
        }
        let NodePayload::Message(message) = payload else {
            unreachable!("checked above");
        };
        let mut long = Vec::new();
        for (index, block) in message.content.iter().enumerate() {
            if let ContentBlock::ToolCall { arguments, .. } = block {
                let mut found = Vec::new();
                string_pointers(
                    arguments,
                    String::new(),
                    MIN_BOUNDED_ARGUMENT_BYTES,
                    &mut found,
                );
                long.extend(
                    found
                        .into_iter()
                        .map(|(bytes, pointer)| (bytes, index, pointer)),
                );
            }
        }
        long.sort_by_key(|(bytes, _, _)| std::cmp::Reverse(*bytes));
        let mut resources = Vec::new();
        for (_, index, pointer) in long {
            if size <= limit {
                break;
            }
            let ContentBlock::ToolCall { arguments, .. } = &mut message.content[index] else {
                continue;
            };
            let Some(Value::String(text)) = arguments.pointer_mut(&pointer) else {
                continue;
            };
            let before = serialized_len(&*text, usize::MAX).unwrap_or_default();
            let resource = self.bound_argument(text, MIN_BOUNDED_ARGUMENT_BYTES)?;
            let after = serialized_len(&*text, usize::MAX).unwrap_or_default();
            let added = serialized_len(&resource, usize::MAX).unwrap_or_default() + 1;
            size = (size + after + added).saturating_sub(before);
            resources.push(resource);
        }
        message.content.extend(resources);
        Ok(())
    }

    fn finish(mut self, finish: Finish) -> Result<PreparedForeign, ImportError> {
        // Everything the import carries besides its nodes (the title, the
        // source's summary, goals and indexed prompts) is redacted too, so
        // no later reader of the prepared import sees a secret.
        let finish = Finish {
            title: finish
                .title
                .map(|title| clip(&self.redact(&title), MAX_TITLE_BYTES).to_owned()),
            prior: finish.prior.map(|prior| PriorSummaryIr {
                text: self.redact(&prior.text),
                ..prior
            }),
            goals: finish.goals.iter().map(|goal| self.redact(goal)).collect(),
            indexed: finish
                .indexed
                .into_iter()
                .map(|prompt| IndexedPrompt {
                    text: self.redact(&prompt.text),
                    ..prompt
                })
                .collect(),
            ..finish
        };
        let agent = self.source.agent;
        let first_at = self
            .drafts
            .iter()
            .find_map(|(_, origin)| timestamp(origin.at));
        let last_at = self
            .drafts
            .iter()
            .rev()
            .find_map(|(_, origin)| timestamp(origin.at));
        let dates = match (first_at, last_at) {
            (Some(first), Some(last)) => {
                let (first, last) = (
                    super::extractive::format_date(first),
                    super::extractive::format_date(last),
                );
                if first == last {
                    first
                } else {
                    format!("{first} to {last}")
                }
            }
            _ => "undated".into(),
        };
        let notice = import_start_notice(
            agent,
            &notice_file_name(&self.source.file_name),
            &notice_hash(&self.source.sha256),
            &dates,
        );
        let mut chain = Chain {
            entries: Vec::new(),
            now: first_at.unwrap_or(self.options.now),
        };
        chain.push(
            None,
            Vec::new(),
            EntryRole::Notice,
            None,
            first_at,
            NodePayload::CustomMessage {
                kind: IMPORT_BOUNDARY_KIND.into(),
                content: vec![ContentBlock::text(notice.clone())],
                display: true,
            },
        );
        if let Some(prior) = &finish.prior {
            // The source's summary sits between the kept notices, so a line
            // in it cannot pose as one.
            let text = neutralize_notice_lines(&prior.text);
            let summary = with_import_notices(
                std::slice::from_ref(&notice),
                &format!("{}\n\n{text}", prior_label(prior)),
            );
            chain.push(
                None,
                finish.prior_lines.clone(),
                EntryRole::Synthetic,
                None,
                prior.at,
                NodePayload::Compaction {
                    summary,
                    first_kept: None,
                    source_revision: 0,
                    system_checkpoint: SystemPatch::default(),
                    controller_notes: None,
                },
            );
        }
        let drafts = std::mem::take(&mut self.drafts);
        self.pair(drafts, &mut chain);
        for entry in &mut chain.entries {
            self.fit_record(&mut entry.payload)?;
        }
        chain.push(
            None,
            Vec::new(),
            EntryRole::Notice,
            None,
            last_at,
            NodePayload::CustomMessage {
                kind: IMPORT_BOUNDARY_KIND.into(),
                content: vec![ContentBlock::text(IMPORT_END_NOTICE)],
                display: true,
            },
        );
        let head = chain
            .entries
            .last()
            .map(|entry| entry.id)
            .unwrap_or_default();
        let session_id = SessionId::new();
        let branch_id = BranchId::new();
        let nodes: Vec<ConversationNode> = chain
            .entries
            .iter()
            .cloned()
            .map(|entry| entry.into_node(session_id, branch_id))
            .collect();
        let projection = project_native(&nodes)?;
        let mut issue_counts = BTreeMap::new();
        for issue in &projection.issues {
            *issue_counts.entry(issue.kind).or_default() += 1;
        }
        if projection.tool_groups.iter().any(|group| !group.complete) {
            *issue_counts
                .entry(IssueKind::IncompleteToolGroup)
                .or_default() += 1;
        }
        Ok(PreparedForeign {
            source: self.source,
            title: finish.title,
            source_cwd: finish.cwd,
            entries: chain.entries,
            head,
            prior: finish.prior,
            goals: finish.goals,
            indexed: finish.indexed,
            findings: self.findings,
            issue_counts,
            redactions: self.redactions.get(),
            attached_sidecars: self.attached,
        })
    }

    /// Writes drafts as nodes, keeping every call paired with one result.
    fn pair(&mut self, drafts: Vec<(Draft, Origin)>, chain: &mut Chain) {
        let agent = self.source.agent.display_name();
        let mut used: BTreeSet<String> = BTreeSet::new();
        let mut pending: Vec<Pending> = Vec::new();
        let mut orphans: Vec<(Vec<ContentBlock>, Origin)> = Vec::new();
        let close = |pending: &mut Vec<Pending>,
                     orphans: &mut Vec<(Vec<ContentBlock>, Origin)>,
                     chain: &mut Chain,
                     findings: &mut ImportFindings,
                     at: Option<TimestampMs>| {
            for call in pending.drain(..) {
                findings.synthetic_results += 1;
                let mut message = Message::text(
                    Role::Tool,
                    format!(
                        "No result was recorded in {agent} for this call. Quip did not run it."
                    ),
                );
                message.tool_call_id = Some(call.id);
                chain.push(
                    None,
                    Vec::new(),
                    EntryRole::Synthetic,
                    None,
                    at,
                    NodePayload::Message(message),
                );
            }
            for (blocks, origin) in orphans.drain(..) {
                findings.orphan_results += 1;
                let mut content = vec![ContentBlock::text(
                    "Tool output (its call was not recorded):",
                )];
                content.extend(blocks);
                let message = Message {
                    role: Role::Assistant,
                    content,
                    tool_call_id: None,
                    model: None,
                    usage: None,
                };
                chain.push(
                    origin.key.clone(),
                    origin.lines.clone(),
                    EntryRole::Source,
                    origin.provenance.clone(),
                    timestamp(origin.at),
                    NodePayload::Message(message),
                );
            }
        };
        for (draft, origin) in drafts {
            let at = timestamp(origin.at);
            match draft {
                Draft::Meta(metadata) => chain.push(
                    origin.key,
                    origin.lines,
                    EntryRole::Source,
                    origin.provenance,
                    at,
                    NodePayload::ImportedMetadata(metadata),
                ),
                Draft::Result { call_id, blocks } => {
                    match pending.iter().position(|call| call.source == call_id) {
                        Some(position) => {
                            let call = pending.remove(position);
                            let message = Message {
                                role: Role::Tool,
                                content: blocks,
                                tool_call_id: Some(call.id),
                                model: None,
                                usage: None,
                            };
                            chain.push(
                                origin.key,
                                origin.lines,
                                EntryRole::Source,
                                origin.provenance,
                                at,
                                NodePayload::Message(message),
                            );
                            if pending.is_empty() {
                                close(&mut pending, &mut orphans, chain, &mut self.findings, at);
                            }
                        }
                        None => orphans.push((blocks, origin)),
                    }
                }
                other => {
                    close(&mut pending, &mut orphans, chain, &mut self.findings, at);
                    let payload = match other {
                        Draft::User(content) => NodePayload::Message(Message {
                            role: Role::User,
                            content,
                            tool_call_id: None,
                            model: None,
                            usage: None,
                        }),
                        Draft::Custom { kind, text } => NodePayload::CustomMessage {
                            kind: kind.into(),
                            content: vec![ContentBlock::text(text)],
                            display: true,
                        },
                        Draft::Assistant { mut blocks, model } => {
                            for block in &mut blocks {
                                if let ContentBlock::ToolCall { call_id, .. } = block {
                                    let source = call_id.clone();
                                    let (base, rewritten) = import_call_id(&source);
                                    if rewritten {
                                        self.findings.rewritten_call_ids += 1;
                                    }
                                    let mut id = base.clone();
                                    let mut suffix = 2;
                                    while used.contains(&id) {
                                        id = format!("{base}-{suffix}");
                                        suffix += 1;
                                    }
                                    if suffix > 2 {
                                        self.findings.duplicate_call_ids += 1;
                                    }
                                    used.insert(id.clone());
                                    *call_id = id.clone();
                                    pending.push(Pending { source, id });
                                }
                            }
                            NodePayload::Message(Message {
                                role: Role::Assistant,
                                content: blocks,
                                tool_call_id: None,
                                model,
                                usage: None,
                            })
                        }
                        Draft::Meta(_) | Draft::Result { .. } => unreachable!("handled above"),
                    };
                    chain.push(
                        origin.key,
                        origin.lines,
                        EntryRole::Source,
                        origin.provenance,
                        at,
                        payload,
                    );
                }
            }
        }
        close(&mut pending, &mut orphans, chain, &mut self.findings, None);
    }
}

struct Chain {
    entries: Vec<PreparedForeignEntry>,
    /// The last timestamp, for nodes without one.
    now: TimestampMs,
}

impl Chain {
    fn push(
        &mut self,
        key: Option<String>,
        lines: Vec<SourceLine>,
        role: EntryRole,
        provenance: Option<Value>,
        at: Option<TimestampMs>,
        payload: NodePayload,
    ) {
        if let Some(at) = at {
            self.now = at;
        }
        let parent = self.entries.last().map(|entry| entry.id);
        self.entries.push(PreparedForeignEntry {
            source_key: key,
            source_lines: lines,
            role,
            provenance,
            id: NodeId::new(),
            parent,
            created_at: self.now,
            payload,
        });
    }
}

/// The bounded shape of a long output: its head, an elision marker and its
/// tail, within [`MAX_INLINE_OUTPUT_BYTES`] and [`MAX_INLINE_OUTPUT_LINES`].
pub fn bounded_text(text: &str) -> String {
    bounded(text, MAX_INLINE_OUTPUT_BYTES, "imported output")
}

/// A long text's head, an elision marker naming `what` and its tail, within
/// `cap` bytes (at least 1 KiB) and [`MAX_INLINE_OUTPUT_LINES`].
fn bounded(text: &str, cap: usize, what: &str) -> String {
    let tail_bytes = 600.min(cap / 4);
    let marker_room = 160;
    let head_limit = cap - tail_bytes - marker_room;
    let mut head_end = floor_char_boundary(text, head_limit);
    // Keep within the line cap, leaving room for the tail's lines.
    let head_lines = MAX_INLINE_OUTPUT_LINES - 100;
    if let Some((index, _)) = text[..head_end].match_indices('\n').nth(head_lines) {
        head_end = index + 1;
    }
    let mut tail_start = text.len().saturating_sub(tail_bytes).max(head_end);
    while !text.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    let tail = &text[tail_start..];
    let tail = match tail.match_indices('\n').nth_back(99) {
        Some((index, _)) => &tail[index + 1..],
        None => tail,
    };
    let elided = text.len() - head_end - tail.len();
    format!(
        "{}\n[… {elided} bytes of {what} elided; the full text is in the attached resource]\n{}",
        &text[..head_end],
        tail
    )
}

/// `text` cut to at most `max` bytes at a character boundary.
fn clip(text: &str, max: usize) -> &str {
    &text[..floor_char_boundary(text, max)]
}

/// The JSON pointer and length of every string in `value` longer than
/// `min` bytes.
fn string_pointers(value: &Value, pointer: String, min: usize, out: &mut Vec<(usize, String)>) {
    match value {
        Value::String(text) if text.len() > min => out.push((text.len(), pointer)),
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                string_pointers(item, format!("{pointer}/{index}"), min, out);
            }
        }
        Value::Object(object) => {
            for (key, item) in object {
                let key = key.replace('~', "~0").replace('/', "~1");
                string_pointers(item, format!("{pointer}/{key}"), min, out);
            }
        }
        _ => {}
    }
}

/// The length of `value` as JSON, or `None` past `limit` bytes.
fn serialized_len(value: &impl serde::Serialize, limit: usize) -> Option<usize> {
    struct Counter {
        bytes: usize,
        limit: usize,
    }
    impl std::io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.bytes = self
                .bytes
                .checked_add(bytes.len())
                .filter(|&total| total <= self.limit)
                .ok_or_else(|| std::io::Error::other("over the limit"))?;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter { bytes: 0, limit };
    serde_json::to_writer(&mut counter, value).ok()?;
    Some(counter.bytes)
}

fn floor_char_boundary(text: &str, index: usize) -> usize {
    let mut end = index.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    end
}

/// Redacts every string in a JSON value.
fn redact_value(value: &Value, secrets: &KnownSecrets) -> Value {
    match value {
        Value::String(text) => Value::String(secrets.redact(text).into_owned()),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| redact_value(item, secrets))
                .collect(),
        ),
        Value::Object(object) => Value::Object(
            object
                .iter()
                .map(|(key, item)| (key.clone(), redact_value(item, secrets)))
                .collect::<Map<String, Value>>(),
        ),
        other => other.clone(),
    }
}
