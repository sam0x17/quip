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

    /// Redacts a settled tool's content and structured details.
    pub fn redact_outcome(&self, outcome: &mut ToolOutcome) {
        let known = self.current();
        content_with(&known, &mut outcome.content);
        json_with(&known, &mut outcome.structured_content);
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
