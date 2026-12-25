//! Credential removal from tool and `!` command output (EP §10.3).

use crate::secrets::{Credentials, KnownSecrets, active::Filter};
use quip_tools::CaptureEdges;
use quip_types::{
    ContentBlock, ItemTag, ReasoningSeal, TextBlobKind, ToolOutcome, secret_use::Reference,
};
use serde_json::Value;
use std::{
    borrow::Cow,
    fmt,
    sync::{Arc, Mutex, PoisonError},
};

/// Gives the credential values a chat's provider configuration holds now,
/// such as a Claude resolution's. A source that returns the same `Arc` while
/// nothing changed costs one pointer comparison per redaction.
pub type CredentialSource = Arc<dyn Fn() -> Option<Arc<Credentials>> + Send + Sync>;

/// Removes a chat's credential values from what its tools and `!` commands
/// return, before the journal records it, so a model never reads them back
/// and a transcript never carries them. The values are the chat snapshot's
/// secrets ([`KnownSecrets`]'s name rule) and the credentials its external
/// provider configuration holds, whatever their names and whether or not a
/// request sends them, matched exactly and replaced with `<redacted:NAME>`.
/// Token shapes are left alone: tool output can hold a file the model edits
/// next. Text and error output are covered, images are not.
///
/// Built per run. With a [`CredentialSource`], values the configuration
/// gains during the run are added before the next redaction; values it
/// drops stay. A terminal's explicitly supplied values use a separate,
/// revocable filter. Clearing one must never leave it in that cache.
#[derive(Default)]
pub struct SecretRedactor {
    known: Mutex<Known>,
    source: Option<CredentialSource>,
    active: Filter<Reference>,
}

/// A prepared prompt must be checked against exactly the set used to
/// scrub it. Once sent, additions can still protect the reply, but any
/// removal invalidates the stream. Always use the same redactor.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct ActiveRevision {
    pub revocations: u64,
    pub entries: usize,
}

impl ActiveRevision {
    pub fn read(secrets: Option<&SecretRedactor>) -> Option<Self> {
        let (revocations, entries) = match secrets {
            Some(s) => s.active.revision()?,
            None => (0, 0),
        };
        Some(Self {
            revocations,
            entries,
        })
    }

    pub fn lost(self, secrets: Option<&SecretRedactor>) -> bool {
        Self::read(secrets).is_none_or(|now| now.revocations != self.revocations)
    }
}

#[derive(Default)]
struct Known {
    secrets: Arc<KnownSecrets>,
    /// The source's last answer, merged into `secrets`.
    seen: Option<Arc<Credentials>>,
}

impl fmt::Debug for SecretRedactor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretRedactor")
            .field("names", &self.names())
            .field("source", &self.source.is_some())
            .finish()
    }
}

impl SecretRedactor {
    pub fn new<N, V>(
        environment: impl IntoIterator<Item = (N, V)>,
        credentials: &Credentials,
    ) -> Self
    where
        N: AsRef<str>,
        V: AsRef<str>,
    {
        Self {
            known: Mutex::new(Known {
                secrets: Arc::new(KnownSecrets::with_credentials(environment, credentials)),
                seen: None,
            }),
            source: None,
            active: Filter::default(),
        }
    }

    /// Also redacts what `source` gives at each redaction.
    pub fn with_source(mut self, source: CredentialSource) -> Self {
        self.source = Some(source);
        self
    }

    /// Share the live filter without granting access to the values.
    pub fn with_active(mut self, filter: Filter<Reference>) -> Self {
        self.active = filter;
        self
    }

    pub fn has_active(&self) -> bool {
        !self.active.is_empty()
    }

    /// An empty binding can receive values during a running operation.
    /// Use this stable property when choosing a capture backend.
    #[doc(hidden)]
    pub fn has_active_binding(&self) -> bool {
        self.active.is_bound()
    }

    /// The revocation counter and current activity for this binding.
    /// A missing binding after attachment makes pending edits unverifiable.
    #[doc(hidden)]
    pub fn active_protection(&self) -> Option<(u64, bool)> {
        self.active.protection()
    }

    /// Wipe an owned string on replacement. The chat memory path handles
    /// provider credentials separately and needs only the live values.
    pub fn scrub_active(&self, text: &mut String) -> bool {
        self.active.scrub(text)
    }

    pub(crate) fn scrub_active_excerpt(&self, text: &mut String, start: bool, end: bool) -> bool {
        self.active.scrub_excerpt(text, start, end)
    }

    pub(crate) fn scrub_active_json(&self, value: &mut Value) {
        self.json_with(&KnownSecrets::default(), value);
    }

    // A schema cannot carry a null limit in place of a number. Omit
    // such a definition from this projection instead.
    pub(crate) fn private_number(&self, value: &Value) -> bool {
        match value {
            Value::Array(items) => items.iter().any(|v| self.private_number(v)),
            Value::Object(items) => items.values().any(|v| self.private_number(v)),
            Value::Number(number) => self.active.matches_scalar(number),
            _ => false,
        }
    }

    // A filtered executable call cannot be substituted for the one the
    // model produced. Detect a changed key or value before dispatch.
    pub(crate) fn matches_active(&self, text: &str) -> bool {
        matches!(self.active.redact(text), Cow::Owned(_))
    }

    /// Test an opaque value without changing any key or argument.
    pub fn matches_active_json(&self, value: &Value) -> bool {
        match value {
            Value::String(text) => self.matches_active(text),
            Value::Array(items) => items.iter().any(|v| self.matches_active_json(v)),
            Value::Object(items) => items
                .iter()
                .any(|(key, value)| self.matches_active(key) || self.matches_active_json(value)),
            Value::Number(number) => self.matches_active(&number.to_string()),
            _ => false,
        }
    }

    /// The values to match now, with the source's newest ones added.
    fn current(&self) -> Arc<KnownSecrets> {
        let latest = self.source.as_ref().and_then(|source| source());
        let mut known = self.known.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(latest) = latest
            && !known
                .seen
                .as_ref()
                .is_some_and(|seen| Arc::ptr_eq(seen, &latest))
        {
            if let Some(more) = known.secrets.with_more(&latest) {
                known.secrets = Arc::new(more);
            }
            known.seen = Some(latest);
        }
        Arc::clone(&known.secrets)
    }

    /// The names whose values are removed.
    pub fn names(&self) -> Vec<String> {
        self.current().names().to_vec()
    }

    pub fn redact<'a>(&self, text: &'a str) -> Cow<'a, str> {
        self.filtered(&self.current(), text, false, false, false)
    }

    /// Filter a line that will be delivered separately from its neighbors.
    pub fn redact_line<'a>(&self, text: &'a str) -> Cow<'a, str> {
        self.filtered(&self.current(), text, true, true, true)
    }

    /// A job's output can start in the middle of a credential or end
    /// while more bytes are still arriving.
    pub fn redact_excerpt<'a>(
        &self,
        text: &'a str,
        cut_start: bool,
        cut_end: bool,
    ) -> Cow<'a, str> {
        self.filtered(&self.current(), text, cut_start, cut_end, false)
    }

    fn filtered<'a>(
        &self,
        known: &KnownSecrets,
        text: &'a str,
        start: bool,
        end: bool,
        line: bool,
    ) -> Cow<'a, str> {
        let active = if start || end {
            self.active.redact_excerpt(text, start, end)
        } else {
            self.active.redact(text)
        };
        if known.is_empty() {
            return active;
        }
        let provider_first = if line {
            known.redact_line(text)
        } else {
            known.redact_excerpt(text, start, end)
        };
        if active == text {
            return provider_first;
        }
        // Matching just the result of one filter can expose the tail of a
        // longer match in the other. Withhold ambiguous overlaps entirely.
        if provider_first == text {
            return active;
        }
        let mut both = provider_first.into_owned();
        self.scrub_input(&mut both, start, end);
        let active_first = if line {
            known.redact_line(&active)
        } else {
            known.redact_excerpt(&active, start, end)
        };
        if active_first == both {
            Cow::Owned(both)
        } else {
            Cow::Borrowed("<redacted>")
        }
    }

    fn scrub_input(&self, text: &mut String, start: bool, end: bool) {
        if start || end {
            self.active.scrub_excerpt(text, start, end);
        } else {
            self.scrub_active(text);
        }
    }

    fn replace(&self, known: &KnownSecrets, text: &mut String, start: bool, end: bool) -> bool {
        if known.is_empty() {
            return self.active.scrub_excerpt(text, start, end);
        }
        let filtered = self.filtered(known, text, start, end, false);
        if filtered != text.as_str() {
            let replacement = filtered.into_owned();
            self.scrub_input(text, start, end);
            *text = replacement;
            return true;
        }
        false
    }

    /// Redacts text in place.
    pub fn redact_string(&self, text: &mut String) {
        self.replace(&self.current(), text, false, false);
    }

    /// Redacts every text block and inline text blob.
    pub fn redact_content(&self, content: &mut [ContentBlock]) {
        self.content_with(&self.current(), content, (false, false));
    }

    /// Filter incoming message text. A changed preview cannot vouch for the
    /// unchanged body behind its blob. The caller must refuse that write.
    #[must_use]
    pub fn redact_incoming_content(&self, content: &mut [ContentBlock]) -> bool {
        self.content_with(&self.current(), content, (false, false))
    }

    /// Redacts strings and matching numeric values in a JSON payload.
    pub fn redact_json(&self, value: &mut Value) {
        self.json_with(&self.current(), value);
    }

    /// Check complete values against the provider snapshot and the active
    /// filter, including bodies outside the inline preview. A storage warning
    /// can change the cut flags *after* filtering, so interpreting them a
    /// second time could reject an ordinary word at the end of a receipt.
    pub(crate) fn can_republish(
        &self,
        outcome: &ToolOutcome,
        blobs: &quip_store::BlobStore,
        max_text_bytes: usize,
    ) -> Result<bool, crate::bridge::BridgeError> {
        let known = self.current();
        if known.is_empty() && !self.has_active() {
            return Ok(true);
        }
        let mut checked = outcome.clone();
        self.content_with(&known, &mut checked.content, (false, false));
        self.json_with(&known, &mut checked.structured_content);
        if &checked != outcome {
            return Ok(false);
        }
        crate::bridge::check_stored_tool_text(outcome, blobs, max_text_bytes, |body| {
            self.filtered(&known, body, false, false, false) == body
        })
    }

    /// Redacts a settled tool's content and structured details.
    pub fn redact_outcome(&self, outcome: &mut ToolOutcome) {
        self.redact_tool(&mut outcome.content, &mut outcome.structured_content);
    }

    pub(crate) fn redact_tool(&self, content: &mut [ContentBlock], details: &mut Value) {
        let known = self.current();
        // First block only. Notes appended to the preview are complete.
        // Keep the existing provider-only behavior for non-shell tools.
        let edges = if matches!(content.first(), Some(ContentBlock::Text { .. }))
            && details["captured_bytes"].is_number()
            && (details["exit_code"].is_number() || self.has_active())
        {
            CaptureEdges::preview(details)
        } else {
            CaptureEdges::default()
        };
        self.content_with(&known, content, (edges.cut_start, edges.cut_end));
        self.json_with(&known, details);
    }

    // Adjacent blocks can be rendered as a single string. Look for a match
    // that individual checks miss without moving text between blocks or
    // moving reasoning outside its seal. Keep separate, complete matches
    // from causing unnecessary redaction at unrelated edges.
    fn spans_boundary(&self, group: &[ContentBlock]) -> bool {
        if group.len() < 2 {
            return false;
        }
        let parts = group
            .iter()
            .filter_map(|block| visible(block).map(|(_, text)| text));
        let mut joined = String::with_capacity(parts.clone().map(str::len).sum());
        for text in parts.clone() {
            joined.push_str(text);
        }
        if !self.scrub_active(&mut joined) {
            return false;
        }
        let mut rest = joined.as_str();
        for text in parts {
            let single = self.active.redact(text);
            let Some(after) = rest.strip_prefix(single.as_ref()) else {
                return true;
            };
            rest = after;
        }
        !rest.is_empty()
    }

    fn content_with(
        &self,
        known: &KnownSecrets,
        content: &mut [ContentBlock],
        first_cut: (bool, bool),
    ) -> bool {
        let active = self.has_active();
        if known.is_empty() && !active {
            return true;
        }
        let mut linked_text_intact = true;
        let mut first = true;
        for group in content.chunk_by_mut(|a, b| active && same_kind(a, b)) {
            let split = self.spans_boundary(group);
            let count = group.len();
            for (index, block) in group.iter_mut().enumerate() {
                let start = (first && first_cut.0) || (split && index > 0);
                let end = (first && first_cut.1) || (split && index + 1 < count);
                first = false;
                match block {
                    ContentBlock::Text { text, item } => {
                        self.scrub_item(item);
                        if self.replace(known, text, start, end) && active {
                            *item = None;
                        }
                    }
                    ContentBlock::Thinking { text, seal } => {
                        self.scrub_seal(seal);
                        if self.replace(known, text, start, end)
                            && active
                            && let Some(seal) = seal
                        {
                            **seal = ReasoningSeal::unreadable();
                        }
                    }
                    ContentBlock::TextBlob {
                        preview,
                        item,
                        seal,
                        ..
                    } => {
                        self.scrub_item(item);
                        self.scrub_seal(seal);
                        if self.replace(known, preview, start, end) && active {
                            linked_text_intact = false;
                            *item = None;
                            if let Some(seal) = seal {
                                **seal = ReasoningSeal::unreadable();
                            }
                        }
                    }
                    ContentBlock::Resource { description, .. } => {
                        self.scrub_active(description);
                    }
                    ContentBlock::Skill {
                        name, source_path, ..
                    } => {
                        self.scrub_active(name);
                        self.scrub_active(source_path);
                    }
                    ContentBlock::ToolCall {
                        arguments, item, ..
                    } if self.has_active() => {
                        self.json_with(known, arguments);
                        self.scrub_item(item);
                    }
                    _ => {}
                }
            }
        }
        linked_text_intact
    }

    // A provider can replay its original wire item instead of the visible
    // text. Discard a tainted tag and keep unreadable reasoning sealed.
    pub(crate) fn scrub_item(&self, item: &mut Option<Box<ItemTag>>) {
        let Some(tag) = item else { return };
        let mut changed = false;
        for text in tag.id.iter_mut().chain(&mut tag.phase) {
            changed |= self.scrub_active(text);
        }
        if let Some(replay) = &mut tag.replay {
            for text in [&mut replay.model, &mut replay.endpoint, &mut replay.raw] {
                changed |= self.scrub_active(text);
            }
        }
        // Escapes can hide values in an otherwise unchanged wire replay.
        if self.has_active() {
            tag.replay = None;
            changed |= tag.id.is_none() && tag.phase.is_none();
        }
        if changed {
            *item = None;
        }
    }

    pub(crate) fn scrub_seal(&self, seal: &mut Option<Box<ReasoningSeal>>) {
        let Some(seal) = seal else { return };
        let mut changed = false;
        for text in [&mut seal.model, &mut seal.endpoint, &mut seal.payload]
            .into_iter()
            .chain(&mut seal.item_id)
            .chain(&mut seal.summary)
        {
            changed |= self.scrub_active(text);
        }
        if changed {
            **seal = ReasoningSeal::unreadable();
        }
    }

    fn json_with(&self, known: &KnownSecrets, value: &mut Value) {
        if known.is_empty() && !self.has_active() {
            return;
        }
        match value {
            Value::String(text) => {
                self.replace(known, text, false, false);
            }
            Value::Number(number) if self.active.matches_scalar(number) => *value = Value::Null,
            Value::Array(items) => items
                .iter_mut()
                .for_each(|item| self.json_with(known, item)),
            Value::Object(fields) => {
                fields
                    .values_mut()
                    .for_each(|item| self.json_with(known, item));
                if self.has_active() {
                    // Reserve every unchanged key before naming collisions.
                    // A rewritten key cannot overwrite existing metadata.
                    let mut changed = Vec::new();
                    for (mut key, value) in std::mem::take(fields) {
                        if self.scrub_active(&mut key) {
                            changed.push((key, value));
                        } else {
                            fields.insert(key, value);
                        }
                    }
                    let mut next = 0;
                    for (mut key, value) in changed {
                        while fields.contains_key(&key) {
                            next += 1;
                            key = format!("<redacted>#{next}");
                        }
                        fields.insert(key, value);
                    }
                }
            }
            _ => {}
        }
    }
}

fn same_kind(a: &ContentBlock, b: &ContentBlock) -> bool {
    matches!((visible(a), visible(b)), (Some((left, _)), Some((right, _))) if left == right)
}

fn visible(block: &ContentBlock) -> Option<(TextBlobKind, &str)> {
    match block {
        ContentBlock::Text { text, .. } => Some((TextBlobKind::Text, text)),
        ContentBlock::Thinking { text, .. } => Some((TextBlobKind::Thinking, text)),
        ContentBlock::TextBlob { kind, preview, .. } => Some((*kind, preview)),
        _ => None,
    }
}

#[cfg(test)]
mod active_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stopped_shell_can_cut_a_value_even_when_the_pipes_drained() {
        let redactor =
            SecretRedactor::new([("API_TOKEN", "a-very-long-value")], &Credentials::new());
        for flag in [
            "timed_out",
            "setup_timed_out",
            "cancelled",
            "background_interrupted",
        ] {
            let mut details = serde_json::json!({
                "exit_code": 143,
                "captured_bytes": 14,
                "output_complete": true
            });
            details[flag] = true.into();
            let mut content = [ContentBlock::text("result a-very�")];
            redactor.redact_tool(&mut content, &mut details);
            assert_eq!(content[0], ContentBlock::text("result <redacted>"));
        }
    }

    #[test]
    fn a_shell_preview_can_be_entirely_a_cut_value() {
        let redactor =
            SecretRedactor::new([("API_TOKEN", "a-very-long-value")], &Credentials::new());
        for (text, start, end) in [
            ("long-value", true, false),
            ("a-very", false, true),
            ("very-long", true, true),
            ("��long-value", true, true),
            ("long-valuea-very", true, true),
        ] {
            let mut outcome = ToolOutcome {
                content: vec![ContentBlock::text(text)],
                is_error: true,
                structured_content: serde_json::json!({
                    "exit_code": 7,
                    "captured_bytes": 256,
                    "display_truncated": start,
                    "output_complete": !end
                }),
            };
            redactor.redact_outcome(&mut outcome);
            assert_eq!(outcome.content[0], ContentBlock::text("<redacted>"));
        }
    }

    #[test]
    fn a_shell_preview_filters_cut_values_even_if_the_attachment_was_lost() {
        let redactor =
            SecretRedactor::new([("API_TOKEN", "a-very-long-value")], &Credentials::new());
        let mut outcome = ToolOutcome {
            content: vec![
                ContentBlock::text("long-value result a-very"),
                ContentBlock::text("a-very-long-value"),
            ],
            is_error: true,
            structured_content: serde_json::json!({
                "exit_code": 0,
                "captured_bytes": 256,
                "display_truncated": true,
                "output_complete": false,
                "output_store_failed": true
            }),
        };
        redactor.redact_outcome(&mut outcome);
        assert_eq!(
            outcome.content[0],
            ContentBlock::text("<redacted> result <redacted>")
        );
        assert_eq!(
            outcome.content[1],
            ContentBlock::text("<redacted:API_TOKEN>")
        );
    }

    #[test]
    fn credential_values_are_removed_wherever_tool_output_carries_them() {
        let mut credentials = Credentials::new();
        credentials.add("ANTHROPIC_API_KEY", "sentinel-settings-key-0002");
        credentials.add("SHORT", "abc");
        let redactor = SecretRedactor::new(
            [
                ("ANTHROPIC_AUTH_TOKEN", "sentinel-env-token-0001"),
                ("HOME", "/Users/me"),
            ],
            &credentials,
        );
        assert_eq!(
            redactor.names(),
            ["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"]
        );
        let mut outcome = ToolOutcome {
            content: vec![
                ContentBlock::text("token=sentinel-env-token-0001\nkey sentinel-settings-key-0002"),
                ContentBlock::text("sk-ant-api03-looks-like-a-key-but-is-not-known-xxxxxxxx abc"),
            ],
            is_error: true,
            structured_content: serde_json::json!({"stderr": ["sentinel-env-token-0001"]}),
        };
        redactor.redact_outcome(&mut outcome);
        let ContentBlock::Text { text, .. } = &outcome.content[0] else {
            panic!("text");
        };
        assert_eq!(
            text,
            "token=<redacted:ANTHROPIC_AUTH_TOKEN>\nkey <redacted:ANTHROPIC_API_KEY>"
        );
        // Unknown token shapes and short values stay.
        let ContentBlock::Text { text, .. } = &outcome.content[1] else {
            panic!("text");
        };
        assert!(text.starts_with("sk-ant-api03-looks-like") && text.ends_with(" abc"));
        assert_eq!(
            outcome.structured_content["stderr"][0],
            "<redacted:ANTHROPIC_AUTH_TOKEN>"
        );
    }

    #[test]
    fn values_a_source_gains_during_a_run_are_redacted_and_kept() {
        let first = Arc::new({
            let mut credentials = Credentials::new();
            credentials.add("ANTHROPIC_AUTH_TOKEN", "sentinel-first-0001");
            credentials
        });
        let current = Arc::new(Mutex::new(Arc::clone(&first)));
        let source = {
            let current = Arc::clone(&current);
            Arc::new(move || Some(Arc::clone(&current.lock().unwrap()))) as CredentialSource
        };
        let redactor =
            SecretRedactor::new(std::iter::empty::<(&str, &str)>(), &first).with_source(source);
        assert_eq!(
            redactor.redact("a sentinel-first-0001"),
            "a <redacted:ANTHROPIC_AUTH_TOKEN>"
        );
        // The configuration now holds another credential and not the first.
        *current.lock().unwrap() = Arc::new({
            let mut credentials = Credentials::new();
            credentials.add("ANTHROPIC_API_KEY", "sentinel-second-0002");
            credentials
        });
        let mut text = "sentinel-first-0001 sentinel-second-0002".to_owned();
        redactor.redact_string(&mut text);
        assert_eq!(
            text,
            "<redacted:ANTHROPIC_AUTH_TOKEN> <redacted:ANTHROPIC_API_KEY>"
        );
        assert!(!format!("{redactor:?}").contains("sentinel"));
    }
}
