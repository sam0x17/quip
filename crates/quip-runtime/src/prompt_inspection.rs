//! Read the actual system message of the last chat request. No history,
//! tool schemas, endpoint credentials or route leases enter the cache.
use crate::{
    ExecutionConfig,
    engine::EngineRoutes,
    execution::{protocol, store_error},
    journal::JournalHandle,
};
use quip_agent::{
    bridge::RequestOptions,
    compaction::SYSTEM_COUNT_USER_MESSAGE,
    executor::{Journal, load_context},
};
use quip_models::{
    CompletionRequest, ModelProvider, OpenAiProvider, RequestMessage, TokenCountExactness,
    UserContent,
};
use quip_store::BlobStore;
use quip_tools::native::Cancellation;
use quip_types::*;
use serde::Deserialize;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{sync::Semaphore, time::timeout};

const VIEW_BYTES: usize = 256 * 1024;
const CAPTURE_BYTES: usize = 4 * 1024 * 1024;
const HISTORY_BYTES: usize = 12 * 1024 * 1024;
pub(crate) const COUNT_LIMIT: Duration = Duration::from_secs(3);

fn prefix(text: &str, mut bytes: usize) -> &str {
    bytes = bytes.min(text.len());
    while !text.is_char_boundary(bytes) {
        bytes -= 1;
    }
    &text[..bytes]
}

struct Snapshot {
    session: SessionId,
    branch: BranchId,
    model: String,
    prompt: String,
    bytes: u64,
    skills: Option<String>,
    /// A model without a matching backend tokenizer cannot be counted.
    alias: Option<String>,
    reasoning: Option<ReasoningLevel>,
    max_output_tokens: Option<u32>,
    revoked: Option<Cancellation>,
}

impl Snapshot {
    fn size(&self) -> usize {
        self.prompt.len() + self.skills.as_ref().map_or(0, String::len)
    }

    fn matches(&self, session: &Session) -> bool {
        self.session == session.id && self.branch == session.active_branch
    }

    /// Metadata as advertised, after filtering and budgeting. Loaded
    /// skill bodies in tool results are deliberately out of scope.
    fn names(&self) -> Vec<String> {
        #[derive(Deserialize)]
        struct Skill {
            name: String,
        }
        self.skills
            .as_deref()
            .and_then(|text| text.rsplit_once("\n\n"))
            .and_then(|(_, json)| serde_json::from_str::<Vec<Skill>>(json).ok())
            .unwrap_or_default()
            .into_iter()
            .map(|skill| skill.name)
            .collect()
    }

    /// Remove the one advertised index and its join separator. A user
    /// prompt that quotes the entire index is ambiguous, so skip that
    /// measurement instead of cutting an arbitrary copy.
    fn without_skills(&self) -> Option<String> {
        let index = self.skills.as_deref().filter(|text| !text.is_empty())?;
        let (before, after) = self.prompt.split_once(index)?;
        if after.contains(index) || !(after.is_empty() || after.starts_with("\n\n")) {
            return None;
        }
        if let Some(prefix) = before.strip_suffix("\n\n") {
            Some(format!("{prefix}{after}"))
        } else if before.is_empty() {
            Some(after.strip_prefix("\n\n").unwrap_or(after).to_owned())
        } else {
            None
        }
    }

    fn request(&self, text: &str) -> CompletionRequest {
        let mut messages = Vec::new();
        if !text.is_empty() {
            messages.push(RequestMessage::system(text.to_owned()));
        }
        messages.push(RequestMessage::User {
            content: vec![UserContent::Text(SYSTEM_COUNT_USER_MESSAGE.into())],
        });
        CompletionRequest {
            messages,
            reasoning: self.reasoning,
            max_output_tokens: self.max_output_tokens,
            ..CompletionRequest::default()
        }
    }
}

/// Shared only by handles to one journal. An ephemeral chat has its own
/// history even if a later chat reuses the same visible id.
#[derive(Clone, Default)]
pub(crate) struct History(Arc<Mutex<VecDeque<Arc<Snapshot>>>>);

impl History {
    pub(crate) fn record(
        &self,
        branch: &Branch,
        model: &str,
        provider: &ModelProvider,
        request: &CompletionRequest,
        skills: Option<&str>,
        revoked: Option<&Cancellation>,
    ) {
        let prompt = match request.messages.first() {
            Some(RequestMessage::System { content }) => content.as_str(),
            _ => "",
        };
        let snapshot = Arc::new(Snapshot {
            session: branch.session_id,
            branch: branch.id,
            model: model.to_owned(),
            prompt: prefix(prompt, CAPTURE_BYTES).to_owned(),
            bytes: prompt.len() as u64,
            skills: skills.map(|text| prefix(text, CAPTURE_BYTES).to_owned()),
            alias: provider
                .supports_token_counting()
                .then(|| provider.model().to_owned()),
            reasoning: request.reasoning,
            max_output_tokens: request.max_output_tokens,
            revoked: revoked.cloned(),
        });
        let mut history = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        history.retain(|item| item.branch != branch.id || item.session != branch.session_id);
        history.push_back(snapshot);
        let mut bytes: usize = history.iter().map(|item| item.size()).sum();
        while history.len() > 32 || bytes > HISTORY_BYTES {
            bytes -= history.pop_front().expect("nonempty prompt history").size();
        }
    }

    fn latest(&self, session: &Session) -> Option<Arc<Snapshot>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .find(|item| item.matches(session))
            .cloned()
    }
}

/// The daemon's own tokenizer configuration. A request never chooses a
/// new provider or launches a model to count tokens.
pub(crate) struct Inspector {
    provider: Option<OpenAiProvider>,
    routes: Option<Arc<EngineRoutes>>,
    admission: Semaphore,
}

impl Inspector {
    pub(crate) fn new(config: Option<&ExecutionConfig>, routes: Option<Arc<EngineRoutes>>) -> Self {
        Self {
            provider: config
                .filter(|_| routes.is_none())
                .map(|config| config.provider.clone()),
            routes,
            admission: Semaphore::new(1),
        }
    }

    pub(crate) async fn inspect(
        &self,
        journal: &JournalHandle,
        id: SessionId,
        blobs: &Arc<BlobStore>,
    ) -> Result<PromptInspection, ProtocolError> {
        let _permit = self
            .admission
            .try_acquire()
            .map_err(|_| protocol(ErrorCode::Busy, "another prompt inspection is running"))?;
        let session = journal.get_session(id).await.map_err(store_error)?;
        if session.archived {
            return Err(protocol(ErrorCode::NotFound, "this chat was deleted"));
        }
        let (snapshot, source) = if let Some(latest) = journal.3.latest(&session) {
            (latest, "Latest request on this branch")
        } else {
            (
                self.projected(journal, &session, blobs).await?,
                "Reconstructed from this chat with the current build",
            )
        };
        let mut result = PromptInspection {
            model: snapshot.model.clone(),
            source: source.to_owned(),
            prompt: prefix(&snapshot.prompt, VIEW_BYTES).to_owned(),
            prompt_bytes: snapshot.bytes,
            skills: snapshot.names(),
            tokens: None,
            skill_tokens: None,
            token_note: String::new(),
        };
        let revoked = snapshot.revoked.clone().unwrap_or_default();
        let measurement = tokio::select! {
            biased;
            _ = revoked.cancelled() => Err("The request's model is no longer active."),
            result = timeout(COUNT_LIMIT, self.measure(&snapshot)) => result.unwrap_or(Err("The tokenizer timed out.")),
        };
        match measurement {
            Ok((total, skills)) => {
                result.tokens = Some(total);
                result.skill_tokens = skills;
                result.token_note = "Model tokenizer difference with and without the system message, including role formatting. Skills use the same comparison with the index removed.".into();
            }
            Err(note) => result.token_note = note.into(),
        }
        let latest = journal.get_session(id).await.map_err(store_error)?;
        if latest.archived || !snapshot.matches(&latest) {
            return Err(protocol(
                ErrorCode::Conflict,
                "the active chat branch changed during inspection",
            ));
        }
        Ok(result)
    }

    /// After a restart or cache eviction, apply this build's request
    /// defaults to the saved journal. The original request and tokenizer
    /// settings are no longer available.
    async fn projected(
        &self,
        journal: &JournalHandle,
        session: &Session,
        blobs: &Arc<BlobStore>,
    ) -> Result<Arc<Snapshot>, ProtocolError> {
        let id = session.id;
        let branch = session.active_branch;
        let preferences = journal
            .call(move |store| store.chat_model_preferences(id))
            .await
            .map_err(store_error)?;
        let model = preferences
            .model
            .or_else(|| {
                self.provider
                    .as_ref()
                    .map(|provider| provider.profile().model.clone())
            })
            .unwrap_or_else(|| "Unknown".into());
        let loaded = load_context(journal, branch, &RequestOptions::default())
            .await
            .map_err(|_| protocol(ErrorCode::Conflict, "the saved prompt cannot be projected"))?;
        let mut system = loaded.projection.system;
        let blobs = blobs.clone();
        tokio::task::spawn_blocking(move || {
            if system.prompt_bytes() > CAPTURE_BYTES as u64 {
                return Err(protocol(
                    ErrorCode::Conflict,
                    "the saved system prompt exceeds the inspection limit",
                ));
            }
            system.resolve(&blobs, None).map_err(|_| {
                protocol(
                    ErrorCode::Conflict,
                    "a saved system prompt section is unavailable",
                )
            })?;
            let prompt = system
                .prompt_text()
                .filter(|text| !text.is_empty())
                .ok_or_else(|| {
                    protocol(
                        ErrorCode::NotFound,
                        "no system prompt yet. Send a message in this chat first.",
                    )
                })?;
            Ok(Arc::new(Snapshot {
                session: id,
                branch,
                model,
                bytes: prompt.len() as u64,
                prompt,
                skills: system
                    .section("skills")
                    .and_then(|value| system.text_of(value))
                    .map(|text| prefix(text, CAPTURE_BYTES).to_owned()),
                alias: None,
                reasoning: None,
                max_output_tokens: None,
                revoked: None,
            }))
        })
        .await
        .map_err(|_| protocol(ErrorCode::Internal, "could not inspect this chat's prompt"))?
    }

    fn tokenizer(&self, snapshot: &Snapshot) -> Result<OpenAiProvider, &'static str> {
        let alias = snapshot
            .alias
            .as_deref()
            .ok_or("No matching model tokenizer is available for this prompt.")?;
        let provider = match &self.routes {
            Some(routes) => routes
                .tokenizer(&snapshot.model, alias)
                .ok_or("The model is unavailable or switching. Inspection never loads it.")?,
            None => self
                .provider
                .as_ref()
                .ok_or("No model tokenizer is configured.")?
                .clone()
                .for_model(alias),
        };
        Ok(provider.without_cache_store())
    }

    async fn measure(&self, snapshot: &Snapshot) -> Result<(u64, Option<u64>), &'static str> {
        if snapshot.prompt.len() as u64 != snapshot.bytes {
            return Err(
                "The complete prompt exceeds the inspection limit. Token counts and the full skill list may be unavailable.",
            );
        }
        let count = |text: &str| {
            let request = snapshot.request(text);
            async move {
                let tokens = self
                    .tokenizer(snapshot)?
                    .count_tokens(&request)
                    .await
                    .map_err(|_| "The model tokenizer could not count this prompt.")?;
                if tokens.exactness != TokenCountExactness::BackendTextAndTools {
                    return Err("Exact tokenizer counts are unavailable.");
                }
                Ok(tokens.input_tokens)
            }
        };
        let baseline = count("").await?;
        let full = count(&snapshot.prompt).await?;
        let total = full
            .checked_sub(baseline)
            .ok_or("The tokenizer returned inconsistent counts.")?;
        let skills = match &snapshot.skills {
            None => Some(0),
            Some(_) => match snapshot.without_skills() {
                Some(text) => count(&text)
                    .await
                    .ok()
                    .and_then(|without| full.checked_sub(without)),
                None => None,
            },
        };
        Ok((total, skills))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inspect_prompt_preserves_utf8_and_removes_only_the_index() {
        assert_eq!(prefix("ok🦀", 4), "ok");
        let mut snapshot = Snapshot {
            session: SessionId::new(),
            branch: BranchId::new(),
            model: "test".into(),
            prompt: "before\n\nindex\n\nafter".into(),
            bytes: 20,
            skills: Some("index".into()),
            alias: None,
            reasoning: None,
            max_output_tokens: None,
            revoked: None,
        };
        assert_eq!(
            snapshot.without_skills().as_deref(),
            Some("before\n\nafter")
        );
        snapshot.prompt = "index\n\nend".into();
        assert_eq!(snapshot.without_skills().as_deref(), Some("end"));
        snapshot.prompt = "index suffix".into();
        assert!(snapshot.without_skills().is_none());
        snapshot.prompt = "index\n\nindex".into();
        assert!(snapshot.without_skills().is_none());
    }
}
