//! System prompt costs counted by a backend's tokenizer.
//!
//! The estimate charges a system prompt and its tool schemas about half
//! again what Qwen's tokenizer counts, and text dense in symbols more, so a
//! large prompt can look larger than it is and leave no room to compact. A
//! daemon counts a prompt once per model and request settings when its
//! estimate is large, when a compaction needs it or when the estimate would
//! refuse the chat, and keeps the count here, keyed by its content, for
//! every later request.

use crate::context::{CUSTOM_PROMPT_SECTION, SystemState};
use sha2::{Digest, Sha256};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// A system prompt with its tool schemas is counted before a chat's first
/// request when its estimate is above this many tokens. Smaller prompts
/// keep the estimate until a compaction needs their count or the estimate
/// would refuse the chat, so their requests are unchanged.
pub const MEASURED_SYSTEM_TOKENS: u64 = 32_768;

/// The counts a [`SystemTokenCache`] keeps. The least recently used goes
/// first.
pub const SYSTEM_TOKEN_CACHE_ENTRIES: usize = 32;

/// How long a failed count of one prompt on one model keeps it from being
/// sent again. Requests meanwhile charge the estimate.
pub const SYSTEM_COUNT_RETRY_AFTER: Duration = Duration::from_secs(60);

/// The user message a system prompt and its tools are counted beside. A
/// request needs a user message with text, and chat templates that require
/// a user query refuse one without it. One space is about a token, which
/// is charged with the prompt and only adds to the count.
pub const SYSTEM_COUNT_USER_MESSAGE: &str = " ";

/// One system prompt with its tool schemas on one model: the model id and a
/// SHA-256 digest of the request settings the count depends on, the
/// rendered prompt and the tools' JSON.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SystemKey {
    model: String,
    digest: [u8; 32],
}

impl SystemKey {
    pub fn new(model: &str, system: &SystemState) -> Self {
        Self::with_settings(model, system, "")
    }

    /// The key of a count that also depends on `settings`: the request
    /// settings a chat template renders differently, such as the protocol,
    /// the reasoning level and the output limit, as the caller writes them.
    pub fn with_settings(model: &str, system: &SystemState, settings: &str) -> Self {
        let mut digest = Sha256::new();
        let mut field = |bytes: &[u8]| {
            digest.update((bytes.len() as u64).to_le_bytes());
            digest.update(bytes);
        };
        field(settings.as_bytes());
        match system.prompt_text() {
            Some(prompt) => field(prompt.as_bytes()),
            // A blob section whose text is unread is keyed by the
            // sections' references after an empty field, so the key never
            // matches a count of a read prompt, which has one field here.
            None => {
                field(&[]);
                field(&serde_json::to_vec(&system.sections).unwrap_or_default());
            }
        }
        // Tool definitions always serialize.
        field(&serde_json::to_vec(&system.tools).unwrap_or_default());
        Self {
            model: model.to_owned(),
            digest: digest.finalize().into(),
        }
    }
}

/// The base and custom prompts a chat's system prompt starts from, before
/// the sections each chat adds. A daemon's clients are shown the newest
/// count of a prompt built from its own base and custom prompts, since they
/// cannot know a chat's other sections.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConfiguredPrompt([u8; 32]);

impl ConfiguredPrompt {
    pub fn new(base: &str, custom: &str) -> Self {
        let mut digest = Sha256::new();
        for text in [base, custom] {
            digest.update((text.len() as u64).to_le_bytes());
            digest.update(text.as_bytes());
        }
        Self(digest.finalize().into())
    }

    /// The prompts `system` starts from: the base text it renders first,
    /// which is a project's `SYSTEM.md` override when it has one and else
    /// the text its first patch wrote, and its custom prompt section. A
    /// child's base text carries its instructions, and an override replaces
    /// the daemon's, so neither matches the daemon's own.
    ///
    /// A base text or custom prompt stored as a blob whose text is unread
    /// gives a digest of zeros, which no configured prompt has.
    pub fn of(system: &SystemState) -> Self {
        let custom = match system.section(CUSTOM_PROMPT_SECTION) {
            Some(value) => system.text_of(value),
            None => Some(""),
        };
        match (system.base_text(), custom) {
            (Some(base), Some(custom)) => Self::new(base, custom),
            _ => Self([0; 32]),
        }
    }
}

/// Counts of system prompts with their tool schemas, shared by every run of
/// one daemon and its clients' displays. A cheap handle: clones share the
/// counts.
#[derive(Clone, Debug, Default)]
pub struct SystemTokenCache(Arc<Mutex<Counts>>);

#[derive(Debug, Default)]
struct Counts {
    /// The least recently used first.
    entries: Vec<Entry>,
    /// Prompts whose count failed, with when, the oldest first.
    failures: Vec<(SystemKey, Instant)>,
    revision: u64,
}

#[derive(Debug)]
struct Entry {
    key: SystemKey,
    configured: ConfiguredPrompt,
    tokens: u64,
}

impl SystemTokenCache {
    fn counts(&self) -> std::sync::MutexGuard<'_, Counts> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The count of exactly this prompt and these tools on this model, which
    /// becomes the most recently used.
    pub fn get(&self, key: &SystemKey) -> Option<u64> {
        let mut counts = self.counts();
        let index = counts.entries.iter().position(|entry| entry.key == *key)?;
        let entry = counts.entries.remove(index);
        let tokens = entry.tokens;
        // Only a newer count for this model and configured prompt can
        // change what configured() returns when this entry moves to the end.
        if counts.entries[index..]
            .iter()
            .rfind(|newer| newer.key.model == key.model && newer.configured == entry.configured)
            .is_some_and(|newer| newer.tokens != tokens)
        {
            counts.revision = counts.revision.wrapping_add(1);
        }
        counts.entries.push(entry);
        Some(tokens)
    }

    /// Keep a count, evicting the least recently used beyond
    /// [`SYSTEM_TOKEN_CACHE_ENTRIES`]. `configured` names the base and custom
    /// prompts the counted system prompt starts from.
    pub fn insert(&self, key: SystemKey, configured: ConfiguredPrompt, tokens: u64) {
        let mut counts = self.counts();
        counts.failures.retain(|(failed, _)| *failed != key);
        counts.entries.retain(|entry| entry.key != key);
        counts.entries.push(Entry {
            key,
            configured,
            tokens,
        });
        let excess = counts
            .entries
            .len()
            .saturating_sub(SYSTEM_TOKEN_CACHE_ENTRIES);
        counts.entries.drain(..excess);
        counts.revision = counts.revision.wrapping_add(1);
    }

    /// Remember that counting `key` failed at `at`, so
    /// [`failed_recently`](Self::failed_recently) keeps it from being sent
    /// again for [`SYSTEM_COUNT_RETRY_AFTER`]. At most
    /// [`SYSTEM_TOKEN_CACHE_ENTRIES`] failures are kept, the oldest dropped
    /// first.
    pub fn insert_failure(&self, key: SystemKey, at: Instant) {
        let mut counts = self.counts();
        counts.failures.retain(|(failed, _)| *failed != key);
        counts.failures.push((key, at));
        let excess = counts
            .failures
            .len()
            .saturating_sub(SYSTEM_TOKEN_CACHE_ENTRIES);
        counts.failures.drain(..excess);
    }

    /// Whether counting `key` failed less than [`SYSTEM_COUNT_RETRY_AFTER`]
    /// before `now`.
    pub fn failed_recently(&self, key: &SystemKey, now: Instant) -> bool {
        self.counts().failures.iter().any(|(failed, at)| {
            failed == key && now.saturating_duration_since(*at) < SYSTEM_COUNT_RETRY_AFTER
        })
    }

    /// The most recently used count on `model` of a prompt configured as
    /// `configured`, for display. It does not change which count is used
    /// least.
    pub fn configured(&self, model: &str, configured: ConfiguredPrompt) -> Option<u64> {
        self.counts()
            .entries
            .iter()
            .rev()
            .find(|entry| entry.key.model == model && entry.configured == configured)
            .map(|entry| entry.tokens)
    }

    /// Snapshot the latest count for each model using these prompts.
    /// A turn can compare models without mixing counts from later requests.
    pub fn configured_counts(
        &self,
        configured: ConfiguredPrompt,
    ) -> std::collections::BTreeMap<String, u64> {
        let mut tokens = std::collections::BTreeMap::new();
        for entry in &self.counts().entries {
            if entry.configured == configured {
                // Entries are ordered from least to most recently used.
                tokens.insert(entry.key.model.clone(), entry.tokens);
            }
        }
        tokens
    }

    /// Changes on insertion and when a lookup changes a configured count.
    pub fn revision(&self) -> u64 {
        self.counts().revision
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::SYSTEM_OVERRIDE_SECTION;
    use quip_types::ToolDefinition;
    use serde_json::json;

    fn configured() -> ConfiguredPrompt {
        ConfiguredPrompt::new("Base instructions.", "")
    }

    fn system(prompt: &str) -> SystemState {
        SystemState::new(
            "Base instructions.",
            vec![(CUSTOM_PROMPT_SECTION.into(), prompt.into())],
            vec![ToolDefinition {
                name: "read".into(),
                description: "Read a file.".into(),
                parameters: json!({"type": "object"}),
            }],
        )
    }

    #[test]
    fn a_count_is_found_only_for_the_same_prompt_tools_and_model() {
        let cache = SystemTokenCache::default();
        let key = SystemKey::new("qwen-a", &system("Keep the tests green."));
        assert_eq!(cache.get(&key), None);
        cache.insert(key.clone(), configured(), 41_210);
        assert_eq!(cache.get(&key), Some(41_210));
        assert_eq!(
            cache.get(&SystemKey::new("qwen-a", &system("Keep the tests green."))),
            Some(41_210),
            "the key is the content, not the state value"
        );
        // The model is part of the key: another tokenizer counts again.
        assert_eq!(
            cache.get(&SystemKey::new("qwen-b", &system("Keep the tests green."))),
            None
        );
        assert_eq!(
            cache.get(&SystemKey::new("qwen-a", &system("Keep the docs current."))),
            None
        );
        // So are the request settings a chat template renders, such as the
        // reasoning level.
        assert_eq!(
            cache.get(&SystemKey::with_settings(
                "qwen-a",
                &system("Keep the tests green."),
                "reasoning high"
            )),
            None
        );
        let mut fewer_tools = system("Keep the tests green.");
        fewer_tools.tools.clear();
        assert_eq!(cache.get(&SystemKey::new("qwen-a", &fewer_tools)), None);
        // The key is the prompt as the model reads it, however its
        // sections are split.
        let mut joined = system("");
        joined.content = "Base instructions.\n\nKeep the tests green.".into();
        assert_eq!(cache.get(&SystemKey::new("qwen-a", &joined)), Some(41_210));
    }

    #[test]
    fn the_thirty_third_count_evicts_the_least_recently_used() {
        let cache = SystemTokenCache::default();
        let key = |index: usize| SystemKey::new("qwen", &system(&format!("Prompt {index}.")));
        for index in 0..SYSTEM_TOKEN_CACHE_ENTRIES {
            cache.insert(key(index), configured(), index as u64);
        }
        // Using the oldest count makes the second the least recently used.
        assert_eq!(cache.get(&key(0)), Some(0));
        cache.insert(key(SYSTEM_TOKEN_CACHE_ENTRIES), configured(), 99);
        assert_eq!(cache.get(&key(1)), None, "evicted");
        assert_eq!(cache.get(&key(0)), Some(0));
        assert_eq!(cache.get(&key(2)), Some(2));
        assert_eq!(cache.get(&key(SYSTEM_TOKEN_CACHE_ENTRIES)), Some(99));
        assert_eq!(cache.counts().entries.len(), SYSTEM_TOKEN_CACHE_ENTRIES);
        // Counting a prompt again replaces its count instead of adding one.
        cache.insert(key(0), configured(), 7);
        assert_eq!(cache.get(&key(0)), Some(7));
        assert_eq!(cache.counts().entries.len(), SYSTEM_TOKEN_CACHE_ENTRIES);
    }

    #[test]
    fn a_failed_count_is_not_sent_again_until_the_retry_interval_passes() {
        let cache = SystemTokenCache::default();
        let key = SystemKey::new("qwen", &system("Keep the tests green."));
        let failed = Instant::now();
        assert!(!cache.failed_recently(&key, failed));
        cache.insert_failure(key.clone(), failed);
        let before = failed + SYSTEM_COUNT_RETRY_AFTER - Duration::from_millis(1);
        assert!(cache.failed_recently(&key, before));
        assert!(!cache.failed_recently(&key, failed + SYSTEM_COUNT_RETRY_AFTER));
        // Another model or prompt is counted as usual.
        let other = SystemKey::new("other", &system("Keep the tests green."));
        assert!(!cache.failed_recently(&other, failed));
        // A failure keeps nothing to display.
        assert_eq!(cache.revision(), 0);
        assert_eq!(cache.get(&key), None);
        // A later count clears it.
        cache.insert(key.clone(), configured(), 41_210);
        assert!(!cache.failed_recently(&key, failed));
        // Only the newest failures are kept.
        let key = |index: usize| SystemKey::new("qwen", &system(&format!("Prompt {index}.")));
        for index in 0..=SYSTEM_TOKEN_CACHE_ENTRIES {
            cache.insert_failure(key(index), failed);
        }
        assert_eq!(cache.counts().failures.len(), SYSTEM_TOKEN_CACHE_ENTRIES);
        assert!(!cache.failed_recently(&key(0), failed));
        assert!(cache.failed_recently(&key(1), failed));
    }

    #[test]
    fn a_display_finds_the_newest_count_of_its_configured_prompt() {
        let cache = SystemTokenCache::default();
        let configured = ConfiguredPrompt::new("Base instructions.", "Keep the tests green.");
        assert_eq!(cache.configured("qwen", configured), None);
        let revision = cache.revision();
        let first = SystemKey::new("qwen", &system("one chat"));
        cache.insert(first.clone(), configured, 40_000);
        assert_ne!(cache.revision(), revision, "a new count is a new revision");
        let same_size = SystemKey::new("qwen", &system("same size"));
        cache.insert(same_size.clone(), configured, 40_000);
        let child = ConfiguredPrompt::new("Base instructions. Report to the parent.", "");
        cache.insert(SystemKey::new("qwen", &system("a child")), child, 1);
        cache.insert(
            SystemKey::new("qwen", &system("another chat")),
            configured,
            41_000,
        );
        assert_eq!(cache.configured("qwen", configured), Some(41_000));
        // Using a count makes it the newest.
        let revision = cache.revision();
        assert_eq!(cache.get(&first), Some(40_000));
        assert_ne!(cache.revision(), revision);
        assert_eq!(cache.configured("qwen", configured), Some(40_000));
        assert_eq!(cache.configured("other", configured), None);
        // Only the newest matching count matters, even when an intervening
        // count differs or another model or prompt was used more recently.
        cache.insert(SystemKey::new("other", &system("one chat")), configured, 12);
        cache.insert(SystemKey::new("qwen", &system("a child")), child, 2);
        let revision = cache.revision();
        assert_eq!(cache.get(&same_size), Some(40_000));
        assert_eq!(cache.revision(), revision);
        let counts = cache.configured_counts(configured);
        assert_eq!(counts.len(), 2);
        assert_eq!(counts["qwen"], 40_000);
        assert_eq!(counts["other"], 12);
        assert_eq!(cache.get(&same_size), Some(40_000));
        assert_eq!(cache.revision(), revision);
        assert_eq!(
            cache.configured(
                "qwen",
                ConfiguredPrompt::new("Base instructions.", "Keep the docs current.")
            ),
            None
        );
        // The two prompts are kept apart, not joined.
        assert_ne!(
            ConfiguredPrompt::new("ab", "c"),
            ConfiguredPrompt::new("a", "bc")
        );
        // A chat's state names its base text and custom prompt section.
        let mut state = system("Keep the tests green.");
        assert_eq!(
            ConfiguredPrompt::of(&state),
            ConfiguredPrompt::new("Base instructions.", "Keep the tests green.")
        );
        state.sections[0].0 = "project_rules".into();
        assert_eq!(
            ConfiguredPrompt::of(&state),
            ConfiguredPrompt::new("Base instructions.", "")
        );
        // A project's SYSTEM.md replaces the base text the model reads, so
        // that chat's count is not one of the daemon's prompt.
        let mut overridden = system("Keep the tests green.");
        overridden
            .sections
            .insert(0, (SYSTEM_OVERRIDE_SECTION.into(), "tiny".into()));
        assert_eq!(
            overridden.prompt_text().as_deref(),
            Some("tiny\n\nKeep the tests green.")
        );
        assert_ne!(
            ConfiguredPrompt::of(&overridden),
            ConfiguredPrompt::new("Base instructions.", "Keep the tests green.")
        );
        assert_eq!(
            ConfiguredPrompt::of(&overridden),
            ConfiguredPrompt::new("tiny", "Keep the tests green.")
        );
        cache.insert(
            SystemKey::new("qwen", &overridden),
            ConfiguredPrompt::of(&overridden),
            5,
        );
        assert_eq!(cache.configured("qwen", configured), Some(40_000));
    }

    #[test]
    fn a_blob_custom_prompt_keys_by_its_text_once_read() {
        use crate::context::store_large_sections;
        use quip_store::BlobStore;
        use quip_types::{MAX_INLINE_SECTION_BYTES, SystemPatch};
        let blobs = BlobStore::in_memory();
        let prompt = "Keep the tests green. ".repeat(MAX_INLINE_SECTION_BYTES / 20);
        let inline = system(&prompt);
        let mut patch = SystemPatch {
            sections: vec![(CUSTOM_PROMPT_SECTION.into(), Some(prompt.as_str().into()))],
            ..SystemPatch::default()
        };
        store_large_sections(&mut patch, &blobs).unwrap();
        let mut stored = system("");
        stored.apply(&patch);
        assert!(stored.sections[0].1.blob().is_some());
        // Unread, the prompt has no key of a read prompt and no configured
        // prompt.
        assert_ne!(
            SystemKey::new("qwen", &stored),
            SystemKey::new("qwen", &inline)
        );
        assert_ne!(ConfiguredPrompt::of(&stored), ConfiguredPrompt::of(&inline));
        // Read, it shares the count of the same text held inline.
        stored.resolve(&blobs, None).unwrap();
        assert_eq!(
            SystemKey::new("qwen", &stored),
            SystemKey::new("qwen", &inline)
        );
        assert_eq!(
            ConfiguredPrompt::of(&stored),
            ConfiguredPrompt::new("Base instructions.", &prompt)
        );
    }
}
