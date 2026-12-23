//! Credential removal from tool and `!` command output (EP §10.3).

use crate::secrets::{Credentials, KnownSecrets};
use quip_types::{ContentBlock, ToolOutcome};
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
/// drops stay, so a run never redacts less than it did.
#[derive(Default)]
pub struct SecretRedactor {
    known: Mutex<Known>,
    source: Option<CredentialSource>,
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
        }
    }

    /// Also redacts what `source` gives at each redaction.
    pub fn with_source(mut self, source: CredentialSource) -> Self {
        self.source = Some(source);
        self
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
        self.current().redact_values(text)
    }

    /// Filter a line that will be delivered separately from its neighbors.
    pub fn redact_line<'a>(&self, text: &'a str) -> Cow<'a, str> {
        self.current().redact_line(text)
    }

    /// A job's output can start in the middle of a credential or end
    /// while more bytes are still arriving.
    pub fn redact_excerpt<'a>(
        &self,
        text: &'a str,
        cut_start: bool,
        cut_end: bool,
    ) -> Cow<'a, str> {
        self.current().redact_excerpt(text, cut_start, cut_end)
    }

    /// Redacts text in place.
    pub fn redact_string(&self, text: &mut String) {
        replace(&self.current(), text);
    }

    /// Redacts every text block and inline text blob.
    pub fn redact_content(&self, content: &mut [ContentBlock]) {
        content_with(&self.current(), content);
    }

    /// Redacts every string in a JSON value.
    pub fn redact_json(&self, value: &mut Value) {
        json_with(&self.current(), value);
    }

    /// Check complete values against a single snapshot. A storage warning
    /// can change the cut flags *after* filtering, so interpreting them a
    /// second time could reject an ordinary word at the end of a receipt.
    pub(crate) fn can_republish(
        &self,
        outcome: &ToolOutcome,
        blobs: &quip_store::BlobStore,
        max_text_bytes: usize,
    ) -> Result<bool, crate::bridge::BridgeError> {
        let known = self.current();
        if known.is_empty() {
            return Ok(true);
        }
        let mut checked = outcome.clone();
        content_with(&known, &mut checked.content);
        json_with(&known, &mut checked.structured_content);
        if &checked != outcome {
            return Ok(false);
        }
        crate::bridge::check_stored_tool_text(outcome, blobs, max_text_bytes, |body| {
            known.redact_values(body) == body
        })
    }

    /// Redacts a settled tool's content and structured details.
    pub fn redact_outcome(&self, outcome: &mut ToolOutcome) {
        self.redact_tool(&mut outcome.content, &mut outcome.structured_content);
    }

    pub(crate) fn redact_tool(&self, content: &mut [ContentBlock], details: &mut Value) {
        let known = self.current();
        // A foreground shell can keep only its tail, including when the
        // attachment store failed. Filter fragments at the preview edges
        // before the bounded result enters the journal or the next turn.
        let rest = match content {
            [ContentBlock::Text { text, .. }, rest @ ..]
                if details["exit_code"].is_number() && details["captured_bytes"].is_number() =>
            {
                let cut_start = details["display_truncated"] == true;
                let cut_end = details["output_complete"] == false
                    || details["timed_out"] == true
                    || details["setup_timed_out"] == true
                    || details["cancelled"] == true
                    || details["background_interrupted"] == true;
                let filtered = known.redact_excerpt(text, cut_start, cut_end);
                if filtered.as_ref() != text.as_str() {
                    *text = filtered.into_owned();
                }
                rest
            }
            blocks => blocks,
        };
        content_with(&known, rest);
        json_with(&known, details);
    }
}

fn replace(known: &KnownSecrets, text: &mut String) {
    if let Cow::Owned(redacted) = known.redact_values(text) {
        *text = redacted;
    }
}

fn content_with(known: &KnownSecrets, content: &mut [ContentBlock]) {
    if known.is_empty() {
        return;
    }
    for block in content {
        match block {
            ContentBlock::Text { text, .. } => replace(known, text),
            ContentBlock::Thinking { text, .. } => replace(known, text),
            ContentBlock::TextBlob { preview, .. } => replace(known, preview),
            _ => {}
        }
    }
}

fn json_with(known: &KnownSecrets, value: &mut Value) {
    if known.is_empty() {
        return;
    }
    match value {
        Value::String(text) => replace(known, text),
        Value::Array(items) => items.iter_mut().for_each(|item| json_with(known, item)),
        Value::Object(fields) => fields.values_mut().for_each(|item| json_with(known, item)),
        _ => {}
    }
}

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
