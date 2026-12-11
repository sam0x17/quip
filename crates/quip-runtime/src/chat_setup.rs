//! Applies a process's model flags and chat name to the chats it opens, as
//! Pi applies `--provider`, `--model`, `--thinking` and `--name` to a new
//! session, and its tool flags, which a chat keeps.
//!
//! The flags resolve once against the daemon's catalog, before any chat
//! exists, so a bad `--model` fails without leaving an empty chat behind.
//! Each chat then gets one chat-model change for what differs from its saved
//! preferences: a model and a level travel together in one batch, so they
//! apply as one revision.
//!
//! Tool flags are saved with the chat, so a chat keeps its selection when a
//! later process opens it. A new chat gets them in the command that creates
//! it. An existing chat's saved selection is replaced by any tool flag the
//! process gives, and kept when it gives none; either way a saved selection
//! is never replaced or kept without a warning that names it.

use crate::{Client, Result, RuntimeError, model_select};
use quip_types::{
    AgentSettings, ChatModel, ChatModelChange, ChatModelState, ChatModelUpdate, ClientAction,
    Command, CommandRequest, ErrorCode, PiThinkingLevel, ProtocolError, Revision, ServerResult,
    SessionId, ToolFlags,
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
    /// The whole tool selection the tool flags ask for, or `None` when the
    /// process gave no tool flag, which leaves each chat's saved selection
    /// as it is.
    pub tools: Option<ToolFlags>,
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
    let offered = model.map_or(&[][..], |model| &model.thinking_levels[..]);
    level
        .clamp(offered)
        .filter(|level| state.preferences.thinking != Some(*level))
        .map(ChatModelChange::Thinking)
}

/// A setup resolved once for the process.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PreparedSetup {
    pub models: ModelChoice,
    pub name: Option<String>,
    /// As in [`ChatSetup::tools`], validated.
    pub tools: Option<ToolFlags>,
}

/// How the chat a setup is applied to was opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChatOrigin {
    /// This process created the chat, with the setup's tool flags in the
    /// command that created it, so its selection needs no check or write.
    Created,
    /// The chat existed before: a resumed or continued chat, or one the
    /// process created without the setup's tool flags.
    Existing,
}

/// Resolves the setup, reading the daemon's catalog only when `--model`
/// names a model. The caller reports the diagnostics and stops on an error
/// before opening a chat. Tool flags are checked here, without the daemon.
pub async fn prepare(
    client: &mut Client,
    setup: &ChatSetup,
) -> Result<(PreparedSetup, Vec<Diagnostic>)> {
    let catalog = if setup.needs_catalog() {
        let ServerResult::ChatModelCatalog(catalog) =
            client.request(ClientAction::ListChatModels).await?
        else {
            return Err(unexpected("catalog"));
        };
        catalog.models
    } else {
        Vec::new()
    };
    Ok(resolve(setup, &catalog))
}

/// [`prepare`] against a catalog the caller already has, such as the one
/// `--list-models` prints, or none when [`ChatSetup::needs_catalog`] is
/// false.
pub fn resolve(setup: &ChatSetup, catalog: &[ChatModel]) -> (PreparedSetup, Vec<Diagnostic>) {
    let (models, mut diagnostics) = setup.models.resolve(catalog);
    if let Some(Err(problem)) = setup.tools.as_ref().map(ToolFlags::validate) {
        diagnostics.push(Diagnostic::error(problem));
    }
    (
        PreparedSetup {
            models,
            name: setup.name.clone(),
            tools: setup.tools.clone(),
        },
        diagnostics,
    )
}

/// Applies a prepared setup to one chat. `first` marks the chat the process
/// opened first, which alone gets the name. Each write is retried once when
/// another client changed the chat in between.
///
/// The warnings to show go to `warnings` as each step makes them, so a
/// later step that fails, or a caller's timeout that drops this future,
/// never loses the warning for a change already made: the caller shows
/// them with the error.
///
/// The tool selection comes first, so the chat is never left with wider
/// tools than the process asked for when a later step fails. An existing
/// chat's selection is replaced by the setup's, with a warning when the
/// chat had a different one saved, and without tool flags it is kept, with a
/// warning when it restricts the chat.
pub async fn apply(
    client: &mut Client,
    session_id: SessionId,
    setup: &PreparedSetup,
    first: bool,
    origin: ChatOrigin,
    warnings: &mut Vec<Diagnostic>,
) -> Result<()> {
    apply_tool_flags(client, session_id, setup, origin, warnings).await?;
    apply_model_and_name(client, session_id, setup, first).await
}

/// The first step of [`apply`]: an existing chat gets the setup's tool
/// selection, or keeps its own without tool flags, and the warning that
/// change or that saved selection calls for goes to `warnings`. A chat the
/// process created with the selection needs nothing. A caller that must not
/// show a chat whose selection the flags did not set runs this step on its
/// own first, and [`apply_model_and_name`] after it.
pub async fn apply_tool_flags(
    client: &mut Client,
    session_id: SessionId,
    setup: &PreparedSetup,
    origin: ChatOrigin,
    warnings: &mut Vec<Diagnostic>,
) -> Result<()> {
    if origin == ChatOrigin::Existing {
        apply_tools(client, session_id, setup.tools.as_ref(), warnings).await?;
    }
    Ok(())
}

/// The steps of [`apply`] after the tool selection: the model and level as
/// one revision, then the name, for the chat the process opened first.
pub async fn apply_model_and_name(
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

/// Gives an existing chat the selection `tools` asks for, or keeps its own
/// without tool flags, and adds the warning that change or that saved
/// selection calls for to `warnings`.
async fn apply_tools(
    client: &mut Client,
    session_id: SessionId,
    tools: Option<&ToolFlags>,
    warnings: &mut Vec<Diagnostic>,
) -> Result<()> {
    let mut retried = false;
    loop {
        let record = match client
            .request(ClientAction::GetChatTools { session_id })
            .await
        {
            Ok(ServerResult::ChatTools(state)) if state.session_id == session_id => state.record,
            Ok(_) => return Err(unexpected("tool selection")),
            Err(RuntimeError::Remote(error)) if error.code == ErrorCode::Internal => {
                return unreadable_tools(client, session_id, tools, error, warnings).await;
            }
            Err(error) => return Err(error),
        };
        let saved = &record.flags;
        let Some(flags) = tools else {
            if !saved.is_default() {
                warnings.push(kept_tools_warning(session_id, saved));
            }
            return Ok(());
        };
        if saved == flags {
            return Ok(());
        }
        let command = CommandRequest::new(Command::SetChatTools {
            session_id,
            expected_revision: record.revision,
            flags: flags.clone(),
        });
        match client
            .request(ClientAction::Execute(Box::new(command)))
            .await
        {
            Err(error) if !retried && conflict(&error) => retried = true,
            Err(error) => return Err(error),
            Ok(_) => {
                if !saved.is_default() {
                    warnings.push(replaced_tools_warning(saved, flags));
                }
                return Ok(());
            }
        }
    }
}

/// Handles an existing chat whose tool selection the daemon cannot read,
/// because the chat's own saved selection or an ancestor's cannot be
/// decoded, as one a later build saved with a field this one does not know
/// can be. The chat's turns stay blocked until that selection is cleared.
///
/// Flags that select every tool clear the chat's own unreadable selection,
/// as `quip session tools --reset` does, with a warning that it was
/// replaced. Otherwise the message names the chat whose selection to clear:
/// without tool flags it is a warning, and the rest of the setup still
/// applies; with tool flags it is the error, because the flags cannot apply
/// to a selection that cannot be read.
async fn unreadable_tools(
    client: &mut Client,
    session_id: SessionId,
    tools: Option<&ToolFlags>,
    error: ProtocolError,
    warnings: &mut Vec<Diagnostic>,
) -> Result<()> {
    // When every read above the chat succeeds, the chat's own selection is
    // the one at fault. A walk that fails leaves the chat to blame.
    let owner = unreadable_ancestor(client, session_id)
        .await
        .ok()
        .flatten()
        .unwrap_or(session_id);
    if owner == session_id && tools.is_some_and(ToolFlags::is_default) {
        // Default flags clear a selection the store cannot decode whatever
        // revision they expect. No record holds this one, so a readable
        // selection, which the flags must not replace unread, conflicts.
        let command = CommandRequest::new(Command::SetChatTools {
            session_id,
            expected_revision: Revision::MAX,
            flags: ToolFlags::default(),
        });
        match client
            .request(ClientAction::Execute(Box::new(command)))
            .await
        {
            Ok(_) => {
                warnings.push(Diagnostic::warning(format!(
                    "Saved tool selection for this chat replaced: a selection this build cannot read \u{2192} {}",
                    ToolFlags::default().describe()
                )));
                return Ok(());
            }
            Err(error) if conflict(&error) => {}
            Err(error) => return Err(error),
        }
    }
    let message = unreadable_tools_message(session_id, owner, &error.message);
    if tools.is_none() {
        warnings.push(Diagnostic::warning(capitalized(&message)));
        return Ok(());
    }
    // `error.code` keeps the daemon's reason; a remote error leaves the
    // connection usable for the rest of the client's work.
    Err(RuntimeError::Remote(ProtocolError { message, ..error }))
}

/// What to tell the user about the chat `session_id`, whose tool selection
/// cannot be read because `owner`'s cannot, which may be the chat itself:
/// `problem`, the daemon's reason, and the command that clears it.
pub fn unreadable_tools_message(session_id: SessionId, owner: SessionId, problem: &str) -> String {
    if owner == session_id {
        format!(
            "this chat's tool selection cannot be read: {problem}. \
             Clear it with quip session tools {owner} --reset."
        )
    } else {
        format!(
            "the tool selection of chat {owner}, above this one, cannot be read: {problem}. \
             Clear it with quip session tools {owner} --reset."
        )
    }
}

fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

/// The highest ancestor of `session_id` whose tool selection the daemon
/// cannot read, if any. A chat's selection cannot be read when its own saved
/// selection or any above it cannot be decoded, so the last failing read on
/// the way up names the chat whose selection to clear.
pub async fn unreadable_ancestor(
    client: &mut Client,
    session_id: SessionId,
) -> Result<Option<SessionId>> {
    let mut found = None;
    let mut next = parent(client, session_id).await?;
    // A chat sits at most this many levels below its root.
    for _ in 0..AgentSettings::MAX_DEPTH {
        let Some(ancestor) = next else { break };
        match client
            .request(ClientAction::GetChatTools {
                session_id: ancestor,
            })
            .await
        {
            Err(RuntimeError::Remote(error)) if error.code == ErrorCode::Internal => {
                found = Some(ancestor);
            }
            // A readable ancestor has nothing unreadable above it, and one
            // the daemon refuses for another reason ends the search.
            Ok(ServerResult::ChatTools(state)) if state.session_id == ancestor => break,
            Err(RuntimeError::Remote(_)) => break,
            Ok(_) => return Err(unexpected("tool selection")),
            Err(error) => return Err(error),
        }
        next = parent(client, ancestor).await?;
    }
    Ok(found)
}

async fn parent(client: &mut Client, session_id: SessionId) -> Result<Option<SessionId>> {
    match client
        .request(ClientAction::GetSession { session_id })
        .await?
    {
        ServerResult::Session(session) if session.id == session_id => Ok(session.parent_id),
        _ => Err(unexpected("session")),
    }
}

/// The warning for an existing chat whose different saved selection the
/// tool flags replaced.
pub fn replaced_tools_warning(saved: &ToolFlags, flags: &ToolFlags) -> Diagnostic {
    Diagnostic::warning(format!(
        "Saved tool selection for this chat replaced: {} \u{2192} {}",
        saved.describe(),
        flags.describe()
    ))
}

/// The warning for an existing chat opened without tool flags that keeps a
/// selection restricting it.
pub fn kept_tools_warning(session_id: SessionId, saved: &ToolFlags) -> Diagnostic {
    Diagnostic::warning(format!(
        "This chat keeps its saved tool selection: {}. Run quip session tools {session_id} --reset to clear it.",
        saved.describe()
    ))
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
        }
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
