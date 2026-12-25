//! The provider sees projections, never substitutions. Check the final
//! projection (including loaded blobs) before counting or sending it.
use super::*;
use crate::redact::SecretRedactor;
use quip_models::PartialResponse;
use quip_tools::CaptureEdges;
use std::sync::atomic::{AtomicU8, Ordering};

#[cfg(test)]
mod tests;

pub(crate) fn request(
    secrets: &SecretRedactor,
    request: &mut CompletionRequest,
) -> Result<(), &'static str> {
    if !secrets.has_active() {
        return Ok(());
    }
    for message in &mut request.messages {
        match message {
            RequestMessage::System { content } => {
                secrets.scrub_active(content);
            }
            RequestMessage::User { content } => {
                let split = split_match(
                    secrets,
                    content.iter().filter_map(|part| match part {
                        UserContent::Text(text) => Some(text.as_str()),
                        _ => None,
                    }),
                );
                for part in content {
                    if let UserContent::Text(text) = part {
                        secrets.scrub_active_excerpt(text, split, split);
                    }
                }
            }
            RequestMessage::Assistant { parts } => {
                assistant(secrets, parts)?;
            }
            RequestMessage::Tool {
                call_id,
                content,
                image_frame,
                ..
            } => {
                secrets.scrub_active(call_id);
                secrets.scrub_active(content);
                if let Some(frame) = image_frame {
                    secrets.scrub_active(&mut frame.header);
                    secrets.scrub_active(&mut frame.footer);
                }
            }
        }
    }
    request.tools.retain_mut(|tool| definition(secrets, tool));
    Ok(())
}

pub(crate) fn definition(secrets: &SecretRedactor, tool: &mut quip_types::ToolDefinition) -> bool {
    // A redaction marker cannot serve as a tool name. Withhold the entire
    // definition so unrelated tools still reach the provider.
    if secrets.scrub_active(&mut tool.name) || secrets.private_number(&tool.parameters) {
        return false;
    }
    secrets.scrub_active(&mut tool.description);
    secrets.scrub_active_json(&mut tool.parameters);
    true
}

// Some adapters concatenate adjacent blocks of the same kind. If a
// match spans a boundary, suppress both pieces at the cut. Never move
// text across blocks, in particular from sealed to unsealed thinking.
fn split_match<'a>(secrets: &SecretRedactor, mut parts: impl Iterator<Item = &'a str>) -> bool {
    let (Some(first), Some(second)) = (parts.next(), parts.next()) else {
        return false;
    };
    let mut joined: String = [first, second].into_iter().chain(parts).collect();
    secrets.scrub_active(&mut joined)
}

fn assistant(secrets: &SecretRedactor, parts: &mut [AssistantPart]) -> Result<(), &'static str> {
    let text_split = split_match(
        secrets,
        parts.iter().filter_map(|part| match part {
            AssistantPart::Text { text, .. } => Some(text.as_str()),
            _ => None,
        }),
    );
    let thought_split = split_match(
        secrets,
        parts.iter().filter_map(|part| match part {
            AssistantPart::Thinking { text, .. } => Some(text.as_str()),
            _ => None,
        }),
    );
    for part in parts {
        match part {
            AssistantPart::Text { text, item } => {
                secrets.scrub_active_excerpt(text, text_split, text_split);
                scrub_tag(secrets, item);
            }
            AssistantPart::Thinking { text, seal } => {
                secrets.scrub_seal(seal);
                if secrets.scrub_active_excerpt(text, thought_split, thought_split)
                    && seal.is_some()
                {
                    *seal = Some(Box::new(ReasoningSeal::unreadable()));
                }
            }
            AssistantPart::ToolCall { call, item } => {
                secrets.scrub_active(&mut call.id);
                // A previous call has a paired result. Dropping the call
                // alone or inventing a replacement name breaks replay.
                if secrets.scrub_active(&mut call.name) {
                    return Err(
                        "A private value overlaps a tool name in this conversation. Clear it before continuing.",
                    );
                }
                secrets.scrub_active_json(&mut call.arguments);
                scrub_tag(secrets, item);
            }
        }
    }
    Ok(())
}

fn scrub_tag(secrets: &SecretRedactor, item: &mut Option<Box<ItemTag>>) {
    secrets.scrub_item(item);
    if let Some(tag) = item {
        // The provider can choose the original JSON instead of the
        // filtered field. Escapes alone defeat literal matching there.
        tag.replay = None;
        if tag.id.is_none() && tag.phase.is_none() {
            *item = None;
        }
    }
}

pub(crate) fn response(
    secrets: &SecretRedactor,
    response: &mut AssistantResponse,
) -> Result<(), &'static str> {
    if !secrets.has_active() {
        return Ok(());
    }
    // Preserve the provider consistency check before any redaction can
    // hide disagreeing output fields or manufacture a valid call.
    if !response.parts.is_empty() && !parts_agree(response) {
        return Err("provider response parts disagree with its output");
    }
    for call in &mut response.tool_calls {
        if secrets.matches_active(&call.name) || secrets.matches_active_json(&call.arguments) {
            return Err("Quip withheld a tool call containing a private value. No calls executed.");
        }
        secrets.scrub_active(&mut call.id);
    }
    if let Some(refusal) = &mut response.refusal {
        secrets.scrub_active(refusal);
    }
    if let FinishReason::Other(reason) = &mut response.finish_reason {
        secrets.scrub_active(reason);
    }
    secrets.scrub_active(&mut response.text);
    secrets.scrub_active(&mut response.thinking);
    if !response.parts.is_empty() {
        assistant(secrets, &mut response.parts)?;
        // Each piece of a split match has its own replacement.
        response.text.clear();
        response.thinking.clear();
        for part in &response.parts {
            match part {
                AssistantPart::Text { text, .. } => response.text.push_str(text),
                AssistantPart::Thinking { text, .. } => response.thinking.push_str(text),
                AssistantPart::ToolCall { .. } => {}
            }
        }
    }
    Ok(())
}

pub(crate) fn error(secrets: &SecretRedactor, error: &mut ModelError) {
    secrets.scrub_active(&mut error.message);
    if let Some(code) = &mut error.provider_code {
        secrets.scrub_active(code);
    }
}

pub(crate) fn partial(secrets: &SecretRedactor, partial: &mut PartialResponse) {
    if !secrets.has_active() {
        return;
    }
    for text in [&mut partial.text, &mut partial.thinking] {
        secrets.scrub_active_excerpt(text, false, true);
    }
    for call in &mut partial.tool_calls {
        secrets.scrub_active_excerpt(&mut call.id, false, true);
        secrets.scrub_active_excerpt(&mut call.name, false, true);
        // Incomplete JSON cannot be decoded reliably. Never persist
        // escaped argument fragments as a recoverable raw attachment.
        call.arguments = "<private arguments withheld>".into();
    }
    if let Some(FinishReason::Other(reason)) = &mut partial.finish_reason {
        secrets.scrub_active(reason);
    }
}

// One operation can outlive the attachment or encounter a registration
// after starting. Never revert to ordinary output once protected. Losing
// even one value prevents safe filtering of the pending bytes.
// Each new operation gets its own observation of the live filter.
pub(crate) struct Protection {
    secrets: Arc<SecretRedactor>,
    revocations: u64,
    state: AtomicU8,
}

impl Protection {
    const EMPTY: u8 = 0;
    const ACTIVE: u8 = 1;
    const LOST: u8 = 2;

    pub(crate) fn new(secrets: &Arc<SecretRedactor>) -> Arc<Self> {
        let (revocations, state) = match secrets.active_protection() {
            Some((generation, true)) => (generation, Self::ACTIVE),
            Some((generation, false)) => (generation, Self::EMPTY),
            None => (0, Self::LOST),
        };
        Arc::new(Self {
            secrets: secrets.clone(),
            revocations,
            state: AtomicU8::new(state),
        })
    }

    pub(crate) fn restart(&self) -> Arc<Self> {
        Self::new(&self.secrets)
    }

    pub(crate) fn private(&self) -> bool {
        let previous = self.state.load(Ordering::Acquire);
        if previous == Self::LOST {
            return true;
        }
        let Some((_, active)) = self
            .secrets
            .active_protection()
            .filter(|(generation, _)| *generation == self.revocations)
        else {
            self.state.store(Self::LOST, Ordering::Release);
            return true;
        };
        if active && previous == Self::EMPTY {
            // Another observer may already have seen a revocation.
            self.state.fetch_max(Self::ACTIVE, Ordering::AcqRel);
        }
        self.state.load(Ordering::Acquire) != Self::EMPTY
    }

    pub(crate) fn lost(&self) -> bool {
        self.private() && self.state.load(Ordering::Acquire) == Self::LOST
    }
}

// Keep the live binding even when the vault is initially empty.
struct ChatArtifacts {
    store: StoredArtifacts,
    protection: Arc<Protection>,
}

impl StoredArtifacts {
    pub fn for_chat(self, secrets: Option<&Arc<SecretRedactor>>) -> Arc<dyn ArtifactSink> {
        self.for_operation(secrets.map(Protection::new))
    }

    pub(crate) fn for_operation(
        self,
        protection: Option<Arc<Protection>>,
    ) -> Arc<dyn ArtifactSink> {
        match protection {
            Some(protection) => Arc::new(ChatArtifacts {
                store: self,
                protection,
            }),
            None => Arc::new(self),
        }
    }
}

// A read itself can block across private entry. Check after the read,
// before the blob store can write that chunk to its staging file.
struct PublicReader<'a> {
    reader: &'a mut dyn Read,
    protection: &'a Protection,
}

impl Read for PublicReader<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        let size = self.reader.read(bytes)?;
        if self.protection.private() {
            return Err(std::io::Error::other("Private entry began during capture"));
        }
        Ok(size)
    }
}

impl ArtifactSink for ChatArtifacts {
    fn is_ephemeral(&self) -> bool {
        self.protection.private() || self.store.is_ephemeral()
    }

    fn keep_capture_in_memory(&self) -> bool {
        self.protection.secrets.has_active_binding() || self.is_ephemeral()
    }

    fn store(
        &self,
        media_type: &str,
        reader: &mut dyn Read,
        max_bytes: u64,
    ) -> Result<BlobRef, ToolError> {
        self.store_filtered(media_type, reader, max_bytes, CaptureEdges::default())
    }

    fn store_capture(
        &self,
        reader: &mut dyn Read,
        max_bytes: u64,
        edges: CaptureEdges,
    ) -> Result<BlobRef, ToolError> {
        self.store_filtered("application/octet-stream", reader, max_bytes, edges)
    }

    fn open(&self, reference: &BlobRef) -> Result<Box<dyn Read + Send>, ToolError> {
        self.store.open(reference)
    }
}

impl ChatArtifacts {
    fn store_filtered(
        &self,
        media_type: &str,
        reader: &mut dyn Read,
        max_bytes: u64,
        edges: CaptureEdges,
    ) -> Result<BlobRef, ToolError> {
        let unavailable =
            || ToolError::Artifact("Could not safely save the private attachment".into());
        if !self.protection.private() {
            return self
                .store
                .0
                .put_with_cancel(
                    PublicReader {
                        reader,
                        protection: &self.protection,
                    },
                    media_type,
                    max_bytes,
                    || self.protection.private(),
                )
                .map_err(|error| {
                    if self.protection.private() {
                        unavailable()
                    } else {
                        ToolError::Artifact(error.to_string())
                    }
                });
        }
        let secrets = &self.protection.secrets;
        if self.protection.lost() || secrets.matches_active(media_type) {
            return Err(unavailable());
        }
        // Keep a bounded UTF-8 copy in memory. A binary payload cannot be
        // filtered correctly by a text filter. Never use lossy decoding.
        let limit = max_bytes.min(8 * 1024 * 1024);
        let mut text = String::new();
        reader
            .take(limit + 1)
            .read_to_string(&mut text)
            .map_err(|_| unavailable())?;
        if text.len() as u64 > limit {
            return Err(unavailable());
        }
        if media_type == "application/json" {
            let mut value = serde_json::from_str(&text).map_err(|_| unavailable())?;
            secrets.scrub_active_json(&mut value);
            if secrets.matches_active_json(&value) {
                return Err(unavailable());
            }
            secrets.scrub_active(&mut text);
            text = serde_json::to_string(&value).map_err(|_| unavailable())?;
        }
        if secrets.scrub_active_excerpt(&mut text, edges.cut_start, edges.cut_end)
            && media_type == "text/markdown"
        {
            // A loaded skill's exact body must agree with its source digest.
            return Err(unavailable());
        }
        if self.protection.lost() || text.len() as u64 > max_bytes {
            return Err(unavailable());
        }
        self.store
            .0
            .put_with_cancel(text.as_bytes(), media_type, max_bytes, || {
                self.protection.lost()
            })
            .map_err(|_| unavailable())
    }
}
