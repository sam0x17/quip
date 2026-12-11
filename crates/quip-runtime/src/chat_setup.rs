//! Applies a process's model flags and chat name to the chats it opens, as
//! Pi applies `--provider`, `--model`, `--thinking` and `--name` to a new
//! session.
//!
//! The flags resolve once against the daemon's catalog, before any chat
//! exists, so a bad `--model` fails without leaving an empty chat behind.
//! Each chat then gets one chat-model change for what differs from its saved
//! preferences: a model and a level travel together in one batch, so they
//! apply as one revision.

use crate::{Client, Result, RuntimeError, model_select};
use quip_types::{
    ChatModel, ChatModelChange, ChatModelState, ChatModelUpdate, ClientAction, Command,
    CommandRequest, ErrorCode, PiThinkingLevel, ProtocolError, ServerResult, SessionId,
};

/// `--provider`, `--model` and `--thinking` as given.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModelRequest {
    pub provider: Option<String>,
    /// A pattern, `provider/id`, or either with a `:<level>` suffix.
    pub model: Option<String>,
    pub thinking: Option<PiThinkingLevel>,
}

/// What one process applies to the chats it opens.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChatSetup {
    pub models: ModelRequest,
    /// Applied once, to the first chat, as Pi applies `--name`.
    pub name: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiagnosticKind {
    Warning,
    Error,
}

/// A message for stderr or a notice, printed as Pi prints it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diagnostic {
    pub kind: DiagnosticKind,
    pub message: String,
}

impl Diagnostic {
    pub fn error(message: impl Into<String>) -> Self {
        Self {
            kind: DiagnosticKind::Error,
            message: message.into(),
        }
    }

    pub fn warning(message: impl Into<String>) -> Self {
        Self {
            kind: DiagnosticKind::Warning,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let label = match self.kind {
            DiagnosticKind::Warning => "Warning",
            DiagnosticKind::Error => "Error",
        };
        write!(f, "{label}: {}", self.message)
    }
}

/// The model and level the flags chose.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModelChoice {
    pub model: Option<String>,
    pub thinking: Option<PiThinkingLevel>,
}

impl ModelRequest {
    /// Chooses a model and level from the daemon's catalog, as Pi's
    /// `buildSessionOptions` does without `--models`: `--provider` needs
    /// `--model`, a `:<level>` suffix supplies the level, and `--thinking`
    /// overrides it. A `--thinking` without a model applies to the chat's
    /// current model.
    pub fn resolve(&self, catalog: &[ChatModel]) -> (ModelChoice, Vec<Diagnostic>) {
        let mut diagnostics = Vec::new();
        let mut choice = ModelChoice::default();
        let model = self.model.as_deref().filter(|model| !model.is_empty());
        if let Some(provider) = self
            .provider
            .as_deref()
            .filter(|provider| !provider.is_empty())
            && model.is_none()
        {
            diagnostics.push(Diagnostic::error(format!(
                "--provider requires --model (for example: --provider {provider} --model <pattern>)"
            )));
        }
        match model_select::resolve_cli_model(self.provider.as_deref(), model, catalog) {
            Ok(Some(found)) => {
                if let Some(warning) = found.warning {
                    diagnostics.push(Diagnostic::warning(warning));
                }
                choice.model = Some(found.model.id.clone());
                choice.thinking = found.thinking;
            }
            Ok(None) => {}
            Err(error) => diagnostics.push(Diagnostic::error(error)),
        }
        if self.thinking.is_some() {
            choice.thinking = self.thinking;
        }
        (choice, diagnostics)
    }

    fn names_a_model(&self) -> bool {
        self.model.as_deref().is_some_and(|model| !model.is_empty())
    }
}

impl ChatSetup {
    /// Whether resolving the setup needs the daemon's catalog, which it does
    /// only when `--model` names a model.
    pub fn needs_catalog(&self) -> bool {
        self.models.names_a_model()
    }
}

impl ModelChoice {
    /// The change that gives a chat this choice, or `None` when its saved
    /// preferences already match. The level is clamped to the chosen model,
    /// or to the chat's current one without a choice, as Pi clamps it; a
    /// model without levels takes none.
    pub fn change(&self, state: &ChatModelState) -> Option<ChatModelChange> {
        let mut changes = Vec::new();
        if let Some(id) = &self.model
            && state.preferences.model.as_ref() != Some(id)
        {
            changes.push(ChatModelChange::Model(id.clone()));
        }
        let id = self.model.as_deref().unwrap_or(&state.display.model);
        let model = state.models.iter().find(|candidate| candidate.id == id);
        if let Some(change) = self
            .thinking
            .and_then(|level| thinking_change(level, model, state))
        {
            changes.push(change);
        }
        match changes.len() {
            0 => None,
            1 => changes.pop(),
            _ => Some(ChatModelChange::Batch(changes)),
        }
    }
}

/// The change that applies Pi's `level` to the chat once `model` is
/// selected, clamped to the levels that model offers, or `None` when it
/// offers none or the chat already has the clamped level.
fn thinking_change(
    level: PiThinkingLevel,
    model: Option<&ChatModel>,
    state: &ChatModelState,
) -> Option<ChatModelChange> {
    // An external model takes efforts instead of levels (EP §6.3).
    if let Some(external) = model.and_then(|model| model.external.as_ref()) {
        return level
            .clamp_by(&external.efforts, |effort| effort_level(&effort.id))
            .filter(|effort| state.preferences.effort.as_deref() != Some(effort.id.as_str()))
            .map(|effort| ChatModelChange::Effort(Some(effort.id.clone())));
    }
    let offered = model.map_or(&[][..], |model| &model.thinking_levels[..]);
    level
        .clamp(offered)
        .filter(|level| state.preferences.thinking != Some(*level))
        .map(ChatModelChange::Thinking)
}

/// The thinking level an effort stands for: its own spelling, and Codex's
/// `none` for `off`. Efforts with no level's spelling are never chosen by a
/// flag.
fn effort_level(effort: &str) -> Option<PiThinkingLevel> {
    match effort {
        "none" => Some(PiThinkingLevel::Off),
        effort => PiThinkingLevel::parse(effort),
    }
}

/// A setup resolved once for the process.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PreparedSetup {
    pub models: ModelChoice,
    pub name: Option<String>,
}

/// Resolves the setup, reading the daemon's catalog only when `--model`
/// names a model. The caller reports the diagnostics and stops on an error
/// before opening a chat.
pub async fn prepare(
    client: &mut Client,
    setup: &ChatSetup,
) -> Result<(PreparedSetup, Vec<Diagnostic>)> {
    let catalog = if setup.needs_catalog() {
        catalog(client).await?
    } else {
        Vec::new()
    };
    Ok(resolve(setup, &catalog))
}

/// The daemon-wide catalog `--model` resolves against.
pub async fn catalog(client: &mut Client) -> Result<Vec<ChatModel>> {
    let ServerResult::ChatModelCatalog(catalog) =
        client.request(ClientAction::ListChatModels).await?
    else {
        return Err(unexpected("catalog"));
    };
    Ok(catalog.models)
}

/// [`prepare`] against a catalog the caller already has, such as the one
/// `--list-models` prints, or none when [`ChatSetup::needs_catalog`] is
/// false.
pub fn resolve(setup: &ChatSetup, catalog: &[ChatModel]) -> (PreparedSetup, Vec<Diagnostic>) {
    let (models, diagnostics) = setup.models.resolve(catalog);
    (
        PreparedSetup {
            models,
            name: setup.name.clone(),
        },
        diagnostics,
    )
}

/// Applies a prepared setup to one chat. `first` marks the chat the process
/// opened first, which alone gets the name. Each write is retried once when
/// another client changed the chat in between.
pub async fn apply(
    client: &mut Client,
    session_id: SessionId,
    setup: &PreparedSetup,
    first: bool,
) -> Result<()> {
    if setup.models != ModelChoice::default() {
        apply_models(client, session_id, &setup.models).await?;
    }
    if first && let Some(name) = &setup.name {
        rename(client, session_id, name).await?;
    }
    Ok(())
}

async fn apply_models(
    client: &mut Client,
    session_id: SessionId,
    choice: &ModelChoice,
) -> Result<()> {
    let mut retried = false;
    loop {
        let ServerResult::ChatModels(state) = client
            .request(ClientAction::GetChatModels { session_id })
            .await?
        else {
            return Err(unexpected("chat model"));
        };
        let Some(change) = choice.change(&state) else {
            return Ok(());
        };
        let update = ClientAction::SetChatModels(ChatModelUpdate {
            session_id,
            expected_revision: state.preferences.revision,
            change,
        });
        match client.request(update).await {
            Err(error) if !retried && conflict(&error) => retried = true,
            result => return result.map(drop),
        }
    }
}

async fn rename(client: &mut Client, session_id: SessionId, name: &str) -> Result<()> {
    let mut retried = false;
    loop {
        let ServerResult::Session(session) = client
            .request(ClientAction::GetSession { session_id })
            .await?
        else {
            return Err(unexpected("session"));
        };
        if session.name == name {
            return Ok(());
        }
        let command = CommandRequest::new(Command::RenameSession {
            session_id,
            expected_revision: session.metadata_revision,
            name: name.to_owned(),
        });
        match client
            .request(ClientAction::Execute(Box::new(command)))
            .await
        {
            Err(error) if !retried && conflict(&error) => retried = true,
            result => return result.map(drop),
        }
    }
}

fn conflict(error: &RuntimeError) -> bool {
    matches!(
        error,
        RuntimeError::Remote(ProtocolError {
            code: ErrorCode::Conflict,
            ..
        })
    )
}

fn unexpected(what: &str) -> RuntimeError {
    RuntimeError::State(format!("daemon returned an unexpected {what} response"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_types::{ChatModelPreferences, DisplayProfile, ReasoningLevel};

    fn model(provider: &str, id: &str, levels: &[ReasoningLevel]) -> ChatModel {
        ChatModel {
            id: id.into(),
            name: id.into(),
            provider: provider.into(),
            thinking_levels: levels.to_vec(),
            ..ChatModel::default()
        }
    }

    const QWEN: [ReasoningLevel; 4] = [
        ReasoningLevel::Off,
        ReasoningLevel::Low,
        ReasoningLevel::High,
        ReasoningLevel::Xhigh,
    ];

    fn catalog() -> Vec<ChatModel> {
        vec![
            model("oMLX", "qwen4-abliterated", &QWEN),
            model("oMLX", "qwen4-standard", &QWEN),
            model("OpenAI-compatible", "plain", &[]),
            model("OpenAI-compatible", "off-only", &[ReasoningLevel::Off]),
        ]
    }

    fn state(preferences: ChatModelPreferences) -> ChatModelState {
        ChatModelState {
            session_id: SessionId::new(),
            display: DisplayProfile {
                model: preferences
                    .model
                    .clone()
                    .unwrap_or_else(|| "qwen4-abliterated".into()),
                thinking: "high".into(),
                context_tokens: 65_536,
                automatic_compaction: true,
            },
            preferences,
            models: catalog(),
            context_limit: 65_536,
            context_choices: vec![65_536],
            context_reason: String::new(),
            context_hint: String::new(),
            default_thinking: Some(ReasoningLevel::High),
            providers: Vec::new(),
        }
    }

    fn external(id: &str, efforts: &[&str]) -> ChatModel {
        ChatModel {
            external: Some(quip_types::ExternalModelInfo {
                provider_id: quip_types::ExternalProviderId::Claude,
                wire_model: id.into(),
                api_window: 1_000_000,
                efforts: efforts
                    .iter()
                    .map(|effort| quip_types::EffortOption {
                        id: (*effort).into(),
                        label: (*effort).into(),
                        description: String::new(),
                    })
                    .collect(),
                default_effort: None,
                image_tier: None,
                billing: quip_types::Billing::Unknown,
                endpoint_label: String::new(),
                via: None,
                untested: false,
            }),
            ..model("Claude", id, &[])
        }
    }

    #[test]
    fn thinking_flags_reach_external_efforts_through_one_clamp() {
        let claude = external("claude/opus", &["low", "medium", "high", "xhigh", "max"]);
        let codex = external(
            "codex/gpt",
            &["none", "low", "medium", "high", "xhigh", "fast"],
        );
        let mut chat = state(ChatModelPreferences::default());
        chat.models.extend([claude.clone(), codex.clone()]);
        let change = |level: &str, model: &ChatModel, effort: Option<&str>| {
            let mut chat = chat.clone();
            chat.preferences.effort = effort.map(Into::into);
            thinking_change(PiThinkingLevel::parse(level).unwrap(), Some(model), &chat)
        };
        let effort = |id: &str| Some(ChatModelChange::Effort(Some(id.into())));
        // The level clamps: itself, else the first above, else the nearest below.
        assert_eq!(change("off", &claude, None), effort("low"));
        assert_eq!(change("medium", &claude, None), effort("medium"));
        assert_eq!(change("max", &codex, None), effort("xhigh"));
        assert_eq!(change("off", &codex, None), effort("none"));
        assert_eq!(change("minimal", &codex, None), effort("low"));
        // A level the chat already has needs no change.
        assert_eq!(change("high", &claude, Some("high")), None);
        // A model with no efforts takes none.
        assert_eq!(change("high", &external("claude/x", &[]), None), None);
        // Switching from a local model sends the model and its effort together.
        let choice = ModelChoice {
            model: Some("claude/opus".into()),
            thinking: Some(PiThinkingLevel::Off),
        };
        assert_eq!(
            choice.change(&chat),
            Some(ChatModelChange::Batch(vec![
                ChatModelChange::Model("claude/opus".into()),
                ChatModelChange::Effort(Some("low".into())),
            ]))
        );
    }

    fn request(
        provider: Option<&str>,
        model: Option<&str>,
        thinking: Option<&str>,
    ) -> ModelRequest {
        ModelRequest {
            provider: provider.map(Into::into),
            model: model.map(Into::into),
            thinking: thinking.map(|level| PiThinkingLevel::parse(level).unwrap()),
        }
    }

    #[test]
    fn thinking_flags_beat_the_suffix_and_errors_use_pi_text() {
        let catalog = catalog();
        let resolve =
            |provider, model, thinking| request(provider, model, thinking).resolve(&catalog);
        assert_eq!(
            resolve(None, Some("standard:low"), None),
            (
                ModelChoice {
                    model: Some("qwen4-standard".into()),
                    thinking: Some(PiThinkingLevel::Low),
                },
                Vec::new()
            )
        );
        assert_eq!(
            resolve(None, Some("standard:low"), Some("max")).0.thinking,
            Some(PiThinkingLevel::Max)
        );
        // --thinking alone applies to the chat's current model.
        assert_eq!(
            resolve(None, None, Some("medium")).0,
            ModelChoice {
                model: None,
                thinking: Some(PiThinkingLevel::Medium),
            }
        );
        let (choice, diagnostics) = resolve(Some("omlx"), None, None);
        assert_eq!(choice, ModelChoice::default());
        assert_eq!(
            diagnostics
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            ["Error: --provider requires --model (for example: --provider omlx --model <pattern>)"]
        );
        let (_, diagnostics) = resolve(None, Some("nosuch"), Some("high"));
        assert_eq!(
            diagnostics,
            [Diagnostic::error(
                "Model \"nosuch\" not found. Use --list-models to see available models."
            )]
        );
        let (_, diagnostics) = resolve(Some("claude"), Some("opus"), None);
        assert_eq!(
            diagnostics[0].message,
            "Unknown provider \"claude\". Use --list-models to see available providers/models."
        );
        assert_eq!(
            request(None, Some("qwen"), None).resolve(&[]).1,
            [Diagnostic::error(model_select::NO_MODELS)]
        );
        // An empty --model chooses nothing, as in Pi.
        assert_eq!(
            resolve(None, Some(""), None),
            (ModelChoice::default(), Vec::new())
        );
    }

    #[test]
    fn changes_skip_saved_values_and_clamp_to_the_resulting_model() {
        let saved = ChatModelPreferences {
            revision: 3,
            model: Some("qwen4-standard".into()),
            thinking: Some(ReasoningLevel::High),
            ..ChatModelPreferences::default()
        };
        let choice = |model: Option<&str>, thinking: Option<PiThinkingLevel>| ModelChoice {
            model: model.map(Into::into),
            thinking,
        };
        assert_eq!(choice(None, None).change(&state(saved.clone())), None);
        // `medium` clamps up to `high`, which the chat already has.
        assert_eq!(
            choice(Some("qwen4-standard"), Some(PiThinkingLevel::Medium))
                .change(&state(saved.clone())),
            None
        );
        assert_eq!(
            choice(None, Some(PiThinkingLevel::Max)).change(&state(saved.clone())),
            Some(ChatModelChange::Thinking(ReasoningLevel::Xhigh))
        );
        assert_eq!(
            choice(Some("qwen4-abliterated"), Some(PiThinkingLevel::Minimal))
                .change(&state(saved.clone())),
            Some(ChatModelChange::Batch(vec![
                ChatModelChange::Model("qwen4-abliterated".into()),
                ChatModelChange::Thinking(ReasoningLevel::Low),
            ]))
        );
        // A model without levels takes none.
        assert_eq!(
            choice(Some("plain"), Some(PiThinkingLevel::High)).change(&state(saved.clone())),
            Some(ChatModelChange::Model("plain".into()))
        );
        // The level is clamped to the chosen model, not the chat's current
        // one: `low` exists on qwen4-standard, but plain takes no level.
        assert_eq!(
            choice(Some("plain"), Some(PiThinkingLevel::Low)).change(&state(saved.clone())),
            Some(ChatModelChange::Model("plain".into()))
        );
        // `max` would be `xhigh` on qwen4-standard but is `off` on off-only.
        assert_eq!(
            choice(Some("off-only"), Some(PiThinkingLevel::Max)).change(&state(saved.clone())),
            Some(ChatModelChange::Batch(vec![
                ChatModelChange::Model("off-only".into()),
                ChatModelChange::Thinking(ReasoningLevel::Off),
            ]))
        );
        // Leaving a model that offers only `off` reaches the full Qwen set:
        // against off-only, `high` would clamp to the saved `off`.
        let off_only = ChatModelPreferences {
            revision: 4,
            model: Some("off-only".into()),
            thinking: Some(ReasoningLevel::Off),
            ..ChatModelPreferences::default()
        };
        assert_eq!(
            choice(Some("qwen4-standard"), Some(PiThinkingLevel::High))
                .change(&state(off_only.clone())),
            Some(ChatModelChange::Batch(vec![
                ChatModelChange::Model("qwen4-standard".into()),
                ChatModelChange::Thinking(ReasoningLevel::High),
            ]))
        );
        // Without a chosen model, the chat's current one decides.
        assert_eq!(
            choice(None, Some(PiThinkingLevel::High)).change(&state(off_only)),
            None
        );
        // A chat following the daemon default still saves an explicit choice.
        assert_eq!(
            choice(Some("qwen4-abliterated"), Some(PiThinkingLevel::High))
                .change(&state(ChatModelPreferences::default())),
            Some(ChatModelChange::Batch(vec![
                ChatModelChange::Model("qwen4-abliterated".into()),
                ChatModelChange::Thinking(ReasoningLevel::High),
            ]))
        );
    }
}
