//! Credential removal from tool and `!` command output (EP §10.3).

use crate::secrets::KnownSecrets;
use quip_types::{ContentBlock, ToolOutcome};
use serde_json::Value;
use std::borrow::Cow;

/// Removes a chat's credential values from what its tools and `!` commands
/// return, before the journal records it, so a model never reads them back
/// and a transcript never carries them. The values are the chat snapshot's
/// secrets ([`KnownSecrets`]'s name rule) and the credentials its external
/// provider resolution sends, matched exactly and replaced with
/// `<redacted:NAME>`. Token shapes are left alone: tool output can hold a
/// file the model edits next. Text and error output are covered, images are
/// not. Built per run, so a refreshed snapshot or a new resolution applies to
/// the next one.
#[derive(Clone, Debug, Default)]
pub struct SecretRedactor {
    known: KnownSecrets,
}

impl SecretRedactor {
    pub fn new<N, V, M, W>(
        environment: impl IntoIterator<Item = (N, V)>,
        credentials: impl IntoIterator<Item = (M, W)>,
    ) -> Self
    where
        N: AsRef<str>,
        V: AsRef<str>,
        M: AsRef<str>,
        W: AsRef<str>,
    {
        Self {
            known: KnownSecrets::with_credentials(environment, credentials),
        }
    }

    /// The names whose values are removed.
    pub fn names(&self) -> &[String] {
        self.known.names()
    }

    pub fn redact<'a>(&self, text: &'a str) -> Cow<'a, str> {
        self.known.redact_values(text)
    }

    /// Redacts text in place.
    pub fn redact_string(&self, text: &mut String) {
        if let Cow::Owned(redacted) = self.redact(text) {
            *text = redacted;
        }
    }

    /// Redacts every text block and inline text blob.
    pub fn redact_content(&self, content: &mut [ContentBlock]) {
        if self.known.is_empty() {
            return;
        }
        for block in content {
            match block {
                ContentBlock::Text { text } => self.redact_string(text),
                ContentBlock::Thinking { text, .. } => self.redact_string(text),
                ContentBlock::TextBlob { preview, .. } => self.redact_string(preview),
                _ => {}
            }
        }
    }

    /// Redacts every string in a JSON value.
    pub fn redact_json(&self, value: &mut Value) {
        if self.known.is_empty() {
            return;
        }
        match value {
            Value::String(text) => self.redact_string(text),
            Value::Array(items) => items.iter_mut().for_each(|item| self.redact_json(item)),
            Value::Object(fields) => fields.values_mut().for_each(|item| self.redact_json(item)),
            _ => {}
        }
    }

    /// Redacts a settled tool's content and structured details.
    pub fn redact_outcome(&self, outcome: &mut ToolOutcome) {
        self.redact_content(&mut outcome.content);
        self.redact_json(&mut outcome.structured_content);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_values_are_removed_wherever_tool_output_carries_them() {
        let redactor = SecretRedactor::new(
            [
                ("ANTHROPIC_AUTH_TOKEN", "sentinel-env-token-0001"),
                ("HOME", "/Users/me"),
            ],
            [
                ("ANTHROPIC_API_KEY", "sentinel-settings-key-0002"),
                ("SHORT", "abc"),
            ],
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
        let ContentBlock::Text { text } = &outcome.content[0] else {
            panic!("text");
        };
        assert_eq!(
            text,
            "token=<redacted:ANTHROPIC_AUTH_TOKEN>\nkey <redacted:ANTHROPIC_API_KEY>"
        );
        // Unknown token shapes and short values stay.
        let ContentBlock::Text { text } = &outcome.content[1] else {
            panic!("text");
        };
        assert!(text.starts_with("sk-ant-api03-looks-like") && text.ends_with(" abc"));
        assert_eq!(
            outcome.structured_content["stderr"][0],
            "<redacted:ANTHROPIC_AUTH_TOKEN>"
        );
    }
}
