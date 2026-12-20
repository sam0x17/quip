//! Applies a process's model flags, chat name, project trust flags and tool
//! flags to the chats it opens: `--provider`, `--model`, `--thinking` and
//! `--name` apply to a new session, `--approve` or `--no-approve` to every
//! chat, and the tool flags to every chat, which keeps them.
//!
//! The flags resolve once against the daemon's catalog, before any chat
//! exists, so a bad `--model` fails without leaving an empty chat behind.
//! Each chat then gets one chat-model change for what differs from its saved
//! preferences: a model and a level travel together in one batch, so they
//! apply as one revision.
//!
//! `--models` gives each chat the models Ctrl+P cycles through, with the
//! level a pattern gave any of them, in the same batch. A chat without
//! history that `--model` does not set also starts on one of those models:
//! the daemon's default model when the scope holds it, otherwise the first.
//!
//! Tool flags are saved with the chat, so a chat keeps its selection when a
//! later process opens it. A new chat gets them in the command that creates
//! it. An existing chat's saved selection is replaced by any tool flag the
//! process gives, and kept when it gives none; either way a saved selection
//! is never replaced or kept without a warning that names it.

use crate::{Client, Result, RuntimeError, model_select};
use quip_types::{
    AgentSettings, ChatModel, ChatModelCatalog, ChatModelChange, ChatModelState, ChatModelUpdate,
    ClientAction, Command, CommandRequest, DecisionSource, DefaultProjectTrust, ErrorCode,
    ProjectTrustChoice, ProjectTrustUpdate, ProjectTrustView, ProtocolError, ResourceTrustState,
    Revision, ServerResult, SessionId, ThinkingLevel, ToolFlags,
};
use std::collections::BTreeMap;

/// `--provider`, `--model`, `--thinking` and `--models` as given.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModelRequest {
    pub provider: Option<String>,
    /// A pattern, `provider/id`, or either with a `:<level>` suffix.
    pub model: Option<String>,
    pub thinking: Option<ThinkingLevel>,
    /// The `--models` patterns, as [`model_select::parse_scope`] splits
    /// them, or `None` without the flag. A value without patterns clears
    /// each chat's scope, so Ctrl+P cycles every model, as the reference's
    /// empty value leaves its session without one. A flag whose patterns
    /// all match no model leaves the scope as saved.
    pub scope: Option<Vec<String>>,
}

/// What one process applies to the chats it opens.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChatSetup {
    pub models: ModelRequest,
    /// Applied once, to the first chat, as `--name` is.
    pub name: Option<String>,
    /// The whole tool selection the tool flags ask for, or `None` when the
    /// process gave no tool flag, which leaves each chat's saved selection
    /// as it is.
    pub tools: Option<ToolFlags>,
    /// `--approve` (`true`) or `--no-approve` (`false`): the chat's own
    /// decision about its folder's project MCP servers and extensions.
    pub approve: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiagnosticKind {
    Warning,
    Error,
}

/// A message for stderr or a notice, printed as it is.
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

/// The model, level and scope the flags chose.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModelChoice {
    pub model: Option<String>,
    /// The level of `--thinking`, else of the `--model` suffix. Without a
    /// model it can only come from `--thinking`.
    pub thinking: Option<ThinkingLevel>,
    /// The scope `--models` chose, empty for a value without patterns, or
    /// `None` when it was not given or its patterns matched no model.
    pub scope: Option<ModelScope>,
}

/// The models `--models` chose for Ctrl+P to cycle through. An empty scope
/// clears the chat's saved one.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModelScope {
    /// Model IDs, each once, in the order the patterns found them.
    pub models: Vec<String>,
    /// The level a pattern's `:<level>` suffix gave a scoped model, as
    /// given: Ctrl+P clamps it to the model when it switches to it.
    pub thinking: BTreeMap<String, ThinkingLevel>,
    /// The model a chat without history starts on when `--model` sets
    /// none: the daemon's default model when the scope holds it, otherwise
    /// the first scoped model. `None` only for an empty scope.
    pub start: Option<String>,
}

impl ModelScope {
    /// The scope of the models `found`, or `None` when it found none. An
    /// ID that several providers offer is kept once, with the level its
    /// first match had, because a chat's scope names models by ID.
    fn new(found: &[model_select::ScopedModel<'_>], default_model: Option<&str>) -> Option<Self> {
        let mut scope = Self::default();
        for scoped in found {
            let id = &scoped.model.id;
            if scope.models.contains(id) {
                continue;
            }
            scope.models.push(id.clone());
            if let Some(level) = scoped.thinking {
                scope.thinking.insert(id.clone(), level);
            }
        }
        scope.start = Some(
            default_model
                .filter(|default| scope.models.iter().any(|id| id == default))
                .or(scope.models.first().map(String::as_str))?
                .to_owned(),
        );
        Some(scope)
    }
}

impl ModelRequest {
    /// Chooses a model, level and scope from the daemon's catalog, as the
    /// upstream `buildSessionOptions` does: `--provider` needs
    /// `--model`, a `:<level>` suffix supplies the level, and `--thinking`
    /// overrides it. A `--thinking` without a model applies to the chat's
    /// current model. The warnings of the `--models` patterns come first.
    pub fn resolve(&self, catalog: &ChatModelCatalog) -> (ModelChoice, Vec<Diagnostic>) {
        let mut diagnostics = Vec::new();
        let mut choice = ModelChoice::default();
        match self.scope.as_deref() {
            None => {}
            Some([]) => choice.scope = Some(ModelScope::default()),
            Some(patterns) => {
                let found = model_select::resolve_scope(patterns, &catalog.models);
                diagnostics.extend(found.warnings.into_iter().map(Diagnostic::warning));
                choice.scope = ModelScope::new(&found.models, catalog.default_model.as_deref());
            }
        }
        let catalog = &catalog.models[..];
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

    fn needs_catalog(&self) -> bool {
        self.model.as_deref().is_some_and(|model| !model.is_empty())
            || self
                .scope
                .as_deref()
                .is_some_and(|patterns| !patterns.is_empty())
    }
}

impl ChatSetup {
    /// Whether resolving the setup needs the daemon's catalog, which it does
    /// only when `--model` names a model or `--models` gives a pattern.
    pub fn needs_catalog(&self) -> bool {
        self.models.needs_catalog()
    }
}

impl ModelChoice {
    /// The change that gives a chat this choice, or `None` when its saved
    /// preferences already match. `empty` says the chat has no history yet,
    /// so a scope without `--model` chooses its model: the scope's start,
    /// with the level its pattern gave unless `--thinking` gives one. An
    /// empty scope clears the chat's scope and its levels and chooses no
    /// model. The level is clamped to the chosen model, or to the chat's
    /// current one without a choice; a model without levels takes none. A
    /// model change carries the level even when the chat has it, because a
    /// model switch without one takes the saved level for the new model.
    /// Without a chosen level a switch to a local model carries the chat's
    /// own, as a resumed session keeps its level when `--model` gives none;
    /// a chat without one follows the saved levels. A switch to a Claude or
    /// Codex model carries no level the flags did not choose, so the chat
    /// uses its own effort when the model offers it, else the one
    /// `[thinking.models]` saves, else the model's default, as after
    /// `/model`. The scope and its levels go first in the batch, so the
    /// daemon checks the levels against the scope the batch leaves.
    pub fn change(&self, state: &ChatModelState, empty: bool) -> Option<ChatModelChange> {
        let mut changes = Vec::new();
        let mut chosen = self.model.as_ref();
        let mut thinking = self.thinking;
        if let Some(scope) = &self.scope {
            if state.preferences.scoped_models != scope.models {
                changes.push(ChatModelChange::Scope(scope.models.clone()));
            }
            if state.preferences.scoped_thinking != scope.thinking {
                changes.push(ChatModelChange::ScopedThinking(scope.thinking.clone()));
            }
            if let Some(start) = &scope.start
                && chosen.is_none()
                && empty
            {
                chosen = Some(start);
                thinking = thinking.or_else(|| scope.thinking.get(start).copied());
            }
        }
        let switching = chosen.is_some_and(|id| state.preferences.model.as_ref() != Some(id));
        if let Some(id) = chosen.filter(|_| switching) {
            changes.push(ChatModelChange::Model(id.clone()));
        }
        let id = chosen.map_or(state.display.model.as_str(), String::as_str);
        let model = state.models.iter().find(|candidate| candidate.id == id);
        let own = state
            .preferences
            .thinking
            .filter(|_| switching && model.is_some_and(|model| model.external.is_none()));
        if let Some(change) = thinking
            .or(own.map(ThinkingLevel::from))
            .and_then(|level| thinking_change(level, model, state, switching))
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

/// The change that applies the thinking `level` to the chat once `model` is
/// selected, clamped to the levels that model offers, or `None` when it
/// offers none or, without a model switch, the chat already has the
/// clamped level.
fn thinking_change(
    level: ThinkingLevel,
    model: Option<&ChatModel>,
    state: &ChatModelState,
    switching: bool,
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
        .filter(|level| switching || state.preferences.thinking != Some(*level))
        .map(ChatModelChange::Thinking)
}

/// The thinking level an effort stands for: its own spelling, and Codex's
/// `none` for `off`. Efforts with no level's spelling are never chosen by a
/// flag.
fn effort_level(effort: &str) -> Option<ThinkingLevel> {
    match effort {
        "none" => Some(ThinkingLevel::Off),
        effort => ThinkingLevel::parse(effort),
    }
}

/// A setup resolved once for the process.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PreparedSetup {
    /// Reserved for creation of the first chat only, including retries.
    pub initial_id: Option<SessionId>,
    pub models: ModelChoice,
    pub name: Option<String>,
    /// As in [`ChatSetup::tools`], validated.
    pub tools: Option<ToolFlags>,
    /// As [`ChatSetup::approve`].
    pub approve: Option<bool>,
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
/// names a model or `--models` gives a pattern. The caller reports the
/// diagnostics and stops on an error before opening a chat. Tool flags are
/// checked here, without the daemon.
pub async fn prepare(
    client: &mut Client,
    setup: &ChatSetup,
) -> Result<(PreparedSetup, Vec<Diagnostic>)> {
    let catalog = if setup.needs_catalog() {
        catalog(client).await?
    } else {
        ChatModelCatalog::default()
    };
    Ok(resolve(setup, &catalog))
}

/// The daemon-wide catalog `--model` and `--models` resolve against, with
/// the daemon's default model, where a scope that holds it starts.
pub async fn catalog(client: &mut Client) -> Result<ChatModelCatalog> {
    let ServerResult::ChatModelCatalog(catalog) =
        client.request(ClientAction::ListChatModels).await?
    else {
        return Err(unexpected("catalog"));
    };
    Ok(catalog)
}

/// [`prepare`] against a catalog the caller already has, such as the one
/// `--list-models` prints, or an empty one when
/// [`ChatSetup::needs_catalog`] is false.
pub fn resolve(setup: &ChatSetup, catalog: &ChatModelCatalog) -> (PreparedSetup, Vec<Diagnostic>) {
    let (models, mut diagnostics) = setup.models.resolve(catalog);
    if let Some(Err(problem)) = setup.tools.as_ref().map(ToolFlags::validate) {
        diagnostics.push(Diagnostic::error(problem));
    }
    (
        PreparedSetup {
            initial_id: None,
            models,
            name: setup.name.clone(),
            tools: setup.tools.clone(),
            approve: setup.approve,
        },
        diagnostics,
    )
}

/// Applies a prepared setup to one chat. `apply_name` gives the chat the
/// setup's name. Only the chat the process opened first gets it, and only
/// when that chat already existed: one the process created got the name in
/// the command that created it, and naming it again could undo a rename
/// another client made since. Each write is retried once when another
/// client changed the chat in between.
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
    apply_name: bool,
    origin: ChatOrigin,
    warnings: &mut Vec<Diagnostic>,
) -> Result<()> {
    apply_tool_flags(client, session_id, setup, origin, warnings).await?;
    apply_model_and_name(client, session_id, setup, apply_name).await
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
    bind_tool_flags(client, session_id, setup, origin, warnings, &mut None).await?;
    Ok(())
}

/// Like [`apply_tool_flags`], retaining the chat whose unreadable selection
/// we tried to reset across automatic retries of the same bind. Clear
/// `repair` on a fresh user choice. Returns false if a retry found that
/// this reset did not stick. The caller can show the chat with the saved
/// restrictions but must leave any launch prompt for the user to review.
pub async fn bind_tool_flags(
    client: &mut Client,
    session_id: SessionId,
    setup: &PreparedSetup,
    origin: ChatOrigin,
    warnings: &mut Vec<Diagnostic>,
    repair: &mut Option<SessionId>,
) -> Result<bool> {
    if origin == ChatOrigin::Created {
        return Ok(true);
    }
    apply_tools(client, session_id, setup.tools.as_ref(), warnings, repair).await
}

/// The steps of [`apply`] after the tool selection: the model, level and
/// scope as one revision, then, when `apply_name` is set, the name, as
/// [`apply`] describes, then the chat's own project trust decision that
/// `--approve` or `--no-approve` asks for.
pub async fn apply_model_and_name(
    client: &mut Client,
    session_id: SessionId,
    setup: &PreparedSetup,
    apply_name: bool,
) -> Result<()> {
    if setup.models != ModelChoice::default() {
        apply_models(client, session_id, &setup.models).await?;
    }
    if apply_name && let Some(name) = &setup.name {
        rename(client, session_id, name).await?;
    }
    if let Some(trusted) = setup.approve {
        apply_trust(client, session_id, trusted).await?;
    }
    Ok(())
}

/// Gives an existing chat the selection `tools` asks for, or keeps its own
/// without tool flags, and adds the warning that change or that saved
/// selection calls for to `warnings`.
///
/// The warning for a replaced selection goes to `warnings` before the
/// change is sent, and comes out again only when the daemon refuses it. A
/// change whose reply never comes, because the connection dropped or the
/// caller gave up waiting, may have been made, and a caller that tries
/// again then finds the new selection saved and nothing left to replace.
async fn apply_tools(
    client: &mut Client,
    session_id: SessionId,
    tools: Option<&ToolFlags>,
    warnings: &mut Vec<Diagnostic>,
    repair: &mut Option<SessionId>,
) -> Result<bool> {
    let reset = tools.is_some_and(ToolFlags::is_default);
    let verify = reset && *repair == Some(session_id);
    // A rebind after a repair is read-only. Use the normal no-flag path
    // to name a restriction or advise how to clear an unreadable record.
    let tools = if verify { None } else { tools };
    let mut retried = false;
    loop {
        let record = match client
            .request(ClientAction::GetChatTools { session_id })
            .await
        {
            Ok(ServerResult::ChatTools(state)) if state.session_id == session_id => state.record,
            Ok(_) => return Err(unexpected("tool selection")),
            Err(RuntimeError::Remote(error)) if selection_decode_error(&error) => {
                // Remember this before the confirming read. A conflict,
                // lost response or timeout can end the bind at any await.
                if reset {
                    *repair = Some(session_id);
                }
                unreadable_tools(client, session_id, tools, error, warnings).await?;
                return Ok(!verify);
            }
            Err(error) => return Err(error),
        };
        let saved = &record.flags;
        let Some(flags) = tools else {
            if !saved.is_default() {
                warnings.push(kept_tools_warning(session_id, saved));
            }
            return Ok(!verify || saved.is_default());
        };
        if saved == flags {
            return Ok(true);
        }
        let command = CommandRequest::new(Command::SetChatTools {
            session_id,
            expected_revision: record.revision,
            flags: flags.clone(),
        });
        let warned = !saved.is_default();
        if warned {
            warnings.push(replaced_tools_warning(saved, flags));
        }
        let result = client
            .request(ClientAction::Execute(Box::new(command)))
            .await;
        // A refusal made no change, so it replaced nothing.
        if warned && matches!(result, Err(RuntimeError::Remote(_))) {
            warnings.pop();
        }
        match result {
            Err(error) if !retried && conflict(&error) => retried = true,
            result => return result.map(|_| true),
        }
    }
}

/// Gives the chat its own trust decision for the folder and resources the
/// daemon shows now: "this session only" with `--approve`, so the folder's
/// current MCP servers and extensions start in this chat alone, or "do not
/// trust (this session only)" with `--no-approve`. It is sent again for each
/// chat the process opens, so a resumed chat approves what its folder holds
/// now. A child chat follows its root chat and is left as it is, and a
/// decision that would change nothing is not sent ([`grant_decides`]).
async fn apply_trust(client: &mut Client, session_id: SessionId, trusted: bool) -> Result<()> {
    let mut retried = false;
    loop {
        let view = read_trust(client, session_id).await?;
        if view.child_of.is_some() || !grant_decides(&view, trusted) {
            return Ok(());
        }
        let update = ClientAction::SetProjectTrust(Box::new(ProjectTrustUpdate {
            session_id,
            choice: if trusted {
                ProjectTrustChoice::TrustSession
            } else {
                ProjectTrustChoice::UntrustSession
            },
            root: view.root,
            expected_manifest_digest: view.manifest_digest,
        }));
        match client.request(update).await {
            // The folder or its resources changed after the read.
            Err(error) if !retried && conflict(&error) => retried = true,
            result => return result.map(drop),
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
    let owner = unreadable_selection(client, session_id).await?;
    if owner.id == session_id && !owner.archived && tools.is_some_and(ToolFlags::is_default) {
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
            Err(error) => return Err(error),
        }
    }
    let message = selection_advice(session_id, &owner, &error.message);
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

/// Only for a `GetChatTools` refusal. The records that query decodes are
/// all tool selections. The store rejects an oversized record before JSON
/// decoding, and allows the same reset in either case. Other journal errors
/// cannot establish which selection, if any, needs a reset.
pub fn selection_decode_error(error: &ProtocolError) -> bool {
    error.code == ErrorCode::Internal
        && (error.message.starts_with("serialization error:")
            || error.message == "corrupt journal: stored record exceeds its size limit")
}

/// The highest ancestor of `session_id` whose tool selection the daemon
/// cannot read, if any. A chat's selection cannot be read when its own saved
/// selection or any above it cannot be decoded, so the last failing read on
/// the way up names the chat whose selection to clear.
pub async fn unreadable_ancestor(
    client: &mut Client,
    session_id: SessionId,
) -> Result<Option<SessionId>> {
    let owner = selection_candidate(client, session_id).await?;
    if owner.id != session_id && selection_unreadable(client, owner.id).await? {
        return Ok(Some(owner.id));
    }
    Ok(None)
}

/// Identify the chat to repair after a tool selection decode error.
/// Never infer a damaged child from a parent repaired during the walk.
pub async fn unreadable_selection(
    client: &mut Client,
    session_id: SessionId,
) -> Result<quip_types::Session> {
    let owner = selection_candidate(client, session_id).await?;
    // The selection may have changed while we read the metadata, even
    // at the root. Confirm it before suggesting or sending a reset.
    if selection_unreadable(client, owner.id).await? {
        return Ok(owner);
    }
    Err(RuntimeError::Remote(ProtocolError::new(
        ErrorCode::Conflict,
        "the tool selection changed during lookup. Retry to see the current selection.",
    )))
}

/// Walk only the ancestors. The starting chat remains the candidate
/// when no ancestor is unreadable, including for a healthy chain.
async fn selection_candidate(
    client: &mut Client,
    session_id: SessionId,
) -> Result<quip_types::Session> {
    let mut owner = selection_session(client, session_id).await?;
    for _ in 0..AgentSettings::MAX_DEPTH {
        let Some(parent) = owner.parent_id else {
            return Ok(owner);
        };
        if !selection_unreadable(client, parent).await? {
            return Ok(owner);
        }
        owner = selection_session(client, parent).await?;
    }
    if owner.parent_id.is_some() {
        return Err(RuntimeError::State(
            "chat ancestry exceeds the maximum depth".into(),
        ));
    }
    Ok(owner)
}

async fn selection_unreadable(client: &mut Client, session_id: SessionId) -> Result<bool> {
    match client
        .request(ClientAction::GetChatTools { session_id })
        .await
    {
        Err(RuntimeError::Remote(error)) if selection_decode_error(&error) => Ok(true),
        Ok(ServerResult::ChatTools(state)) if state.session_id == session_id => Ok(false),
        Ok(_) => Err(unexpected("tool selection")),
        Err(error) => Err(error),
    }
}

async fn selection_session(
    client: &mut Client,
    session_id: SessionId,
) -> Result<quip_types::Session> {
    match client
        .request(ClientAction::GetSession { session_id })
        .await?
    {
        ServerResult::Session(session) if session.id == session_id => Ok(session),
        _ => Err(unexpected("session")),
    }
}

/// Archived chats can be read, but a reset requires an active chat tree.
pub fn selection_advice(
    session_id: SessionId,
    owner: &quip_types::Session,
    problem: &str,
) -> String {
    if owner.archived {
        return format!(
            "the tool selection of archived chat {} cannot be read: {problem}. \
             Restore it with quip session unarchive {} before running quip session tools {} --reset.",
            owner.id, owner.root_id, owner.id
        );
    }
    unreadable_tools_message(session_id, owner.id, problem)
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

/// Whether the chat's own decision, trusted when `trusted`, can change what
/// starts in the chat `view` shows. A persistent chat keeps a trusted
/// decision until the chat is deleted, and the store holds at most 512
/// chat decisions, so saving one that decides
/// nothing, once per run of a command in a loop, would fill the store or
/// push out the untrusted decisions that do decide something. Unless it
/// replaces the chat's decision of the other kind, it is not saved when:
///
/// - the folder defines no valid resource and `default_project_trust` is
///   not `always`, so nothing starts with or without it; or
/// - with `--no-approve`, a saved decision or the chat's own already keeps
///   the folder untrusted. A later decision replaces either alike; only
///   removing that decision would leave the folder to be decided again.
///
/// A resource added to the folder later then follows the folder's decision
/// and the policy, as in a chat opened without the flag: it starts only if a
/// saved decision approved exactly that resource, or the policy becomes
/// `always`.
fn grant_decides(view: &ProjectTrustView, trusted: bool) -> bool {
    if view.session_grant == Some(!trusted) {
        return true;
    }
    let none_valid = view.omitted_resources == 0
        && view
            .resources
            .iter()
            .all(|resource| matches!(resource.state, ResourceTrustState::Invalid { .. }));
    if none_valid && view.policy != DefaultProjectTrust::Always {
        return false;
    }
    let kept_untrusted = !view.folder.trusted
        && !matches!(
            view.folder.source,
            DecisionSource::Policy | DecisionSource::Undecided
        );
    trusted || !kept_untrusted
}

async fn read_trust(client: &mut Client, session_id: SessionId) -> Result<ProjectTrustView> {
    match client
        .request(ClientAction::GetProjectTrust { session_id })
        .await?
    {
        ServerResult::ProjectTrust(view) => Ok(*view),
        _ => Err(unexpected("project trust")),
    }
}

/// What print mode says when a folder that is not trusted defines project
/// resources that could start.
pub const UNTRUSTED_NOTICE: &str = "Project MCP servers and extensions are ignored because this project is not trusted. Use --approve or quip trust allow.";

/// What print mode says when a trusted folder's resources are new or changed
/// since the decision.
pub const CHANGED_NOTICE: &str = "Project resources changed since they were trusted; new or changed MCP servers and extensions are ignored. Run quip trust status.";

/// The notice for a chat whose folder defines valid project resources that
/// do not start, or `None` when every valid one starts. An invalid resource
/// can never start, so it needs no decision.
pub fn trust_notice(view: &ProjectTrustView) -> Option<&'static str> {
    let ignored = view.resources.iter().any(|resource| {
        !resource.admitted && !matches!(resource.state, ResourceTrustState::Invalid { .. })
    });
    match (ignored, view.effective_trusted) {
        (false, _) => None,
        (true, false) => Some(UNTRUSTED_NOTICE),
        (true, true) => Some(CHANGED_NOTICE),
    }
}

/// Reads the chat's project trust for [`trust_notice`]. A daemon that does
/// not serve project trust refuses the read, and then nothing is said. A
/// daemon that drains to stop refuses it too; that refusal is returned, so
/// that the caller can read the notice from the daemon that starts next.
pub async fn read_trust_notice(
    client: &mut Client,
    session_id: SessionId,
) -> Result<Option<&'static str>> {
    match read_trust(client, session_id).await {
        Ok(view) => Ok(trust_notice(&view)),
        Err(error) if crate::daemon_state::is_draining(&error) => Err(error),
        Err(RuntimeError::Remote(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

async fn apply_models(
    client: &mut Client,
    session_id: SessionId,
    choice: &ModelChoice,
) -> Result<()> {
    // Only a scope with a start and no `--model` asks whether the chat has
    // history.
    let empty = choice.model.is_none()
        && choice
            .scope
            .as_ref()
            .is_some_and(|scope| scope.start.is_some())
        && !has_history(client, session_id).await?;
    let mut retried = false;
    loop {
        let ServerResult::ChatModels(state) = client
            .request(ClientAction::GetChatModels { session_id })
            .await?
        else {
            return Err(unexpected("chat model"));
        };
        let Some(change) = choice.change(&state, empty) else {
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

/// Whether the chat's active branch holds any history.
async fn has_history(client: &mut Client, session_id: SessionId) -> Result<bool> {
    let ServerResult::Session(session) = client
        .request(ClientAction::GetSession { session_id })
        .await?
    else {
        return Err(unexpected("session"));
    };
    let branch_id = session.active_branch;
    match client
        .request(ClientAction::GetBranch { branch_id })
        .await?
    {
        ServerResult::Branch(branch) if branch.id == branch_id => Ok(branch.head.is_some()),
        _ => Err(unexpected("branch")),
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
    use quip_types::{
        ChangedPart, ChatModelPreferences, DisplayProfile, FolderDecision, ProjectResourceInfo,
        ProjectResourceKind, ReasoningLevel,
    };

    #[test]
    fn print_mode_names_valid_resources_that_will_not_start() {
        let resource = |state, admitted| ProjectResourceInfo {
            id: "mcp/notes".into(),
            kind: ProjectResourceKind::McpStdio,
            name: "notes".into(),
            source: ".quip/mcp.json".into(),
            summary: "./server.sh".into(),
            state,
            admitted,
        };
        let view = |effective_trusted, resources| ProjectTrustView {
            session_id: SessionId::new(),
            root: "/work".into(),
            parent: Some("/".into()),
            saved: None,
            session_grant: None,
            folder: FolderDecision {
                trusted: effective_trusted,
                source: DecisionSource::Policy,
            },
            effective_trusted,
            child_of: None,
            policy: DefaultProjectTrust::Ask,
            prompt: None,
            manifest_digest: "sha256:0".into(),
            resources,
            omitted_resources: 0,
            diagnostics: Vec::new(),
            store_problem: None,
        };
        let invalid = || {
            resource(
                ResourceTrustState::Invalid {
                    reason: "no such file".into(),
                },
                false,
            )
        };
        // Nothing to start, or everything valid starts.
        assert_eq!(trust_notice(&view(false, Vec::new())), None);
        assert_eq!(trust_notice(&view(false, vec![invalid()])), None);
        assert_eq!(
            trust_notice(&view(
                true,
                vec![resource(ResourceTrustState::Approved, true), invalid()]
            )),
            None
        );
        // `default_project_trust = "always"` starts new resources.
        assert_eq!(
            trust_notice(&view(true, vec![resource(ResourceTrustState::New, true)])),
            None
        );
        assert_eq!(
            trust_notice(&view(false, vec![resource(ResourceTrustState::New, false)])),
            Some(UNTRUSTED_NOTICE)
        );
        assert_eq!(
            trust_notice(&view(
                false,
                vec![resource(ResourceTrustState::Disabled, false)]
            )),
            Some(UNTRUSTED_NOTICE)
        );
        assert_eq!(
            trust_notice(&view(
                true,
                vec![
                    resource(ResourceTrustState::Approved, true),
                    resource(
                        ResourceTrustState::Changed {
                            parts: vec![ChangedPart::Definition]
                        },
                        false
                    ),
                ]
            )),
            Some(CHANGED_NOTICE)
        );
    }

    #[test]
    fn a_chat_decision_that_changes_nothing_is_not_saved() {
        let resource = |state| ProjectResourceInfo {
            id: "mcp/notes".into(),
            kind: ProjectResourceKind::McpStdio,
            name: "notes".into(),
            source: ".quip/mcp.json".into(),
            summary: "./server.sh".into(),
            state,
            admitted: false,
        };
        let invalid = || {
            resource(ResourceTrustState::Invalid {
                reason: "no such file".into(),
            })
        };
        let view = |source, trusted, resources| ProjectTrustView {
            session_id: SessionId::new(),
            root: "/work".into(),
            parent: Some("/".into()),
            saved: None,
            session_grant: None,
            folder: FolderDecision { trusted, source },
            effective_trusted: trusted,
            child_of: None,
            policy: DefaultProjectTrust::Ask,
            prompt: None,
            manifest_digest: "sha256:0".into(),
            resources,
            omitted_resources: 0,
            diagnostics: Vec::new(),
            store_problem: None,
        };
        let undecided = |resources| view(DecisionSource::Undecided, false, resources);
        let denied = |resources| {
            view(
                DecisionSource::Record {
                    path: "/work".into(),
                },
                false,
                resources,
            )
        };
        let decides =
            |view: &ProjectTrustView| (grant_decides(view, true), grant_decides(view, false));

        // No valid resource: nothing starts either way.
        assert_eq!(decides(&undecided(Vec::new())), (false, false));
        assert_eq!(decides(&undecided(vec![invalid()])), (false, false));
        assert_eq!(decides(&denied(vec![invalid()])), (false, false));
        let trusted_above = view(
            DecisionSource::Inherited { path: "/".into() },
            true,
            Vec::new(),
        );
        assert_eq!(decides(&trusted_above), (false, false));
        // Valid resources past the 64 the view lists may start.
        let omitted = ProjectTrustView {
            omitted_resources: 1,
            ..undecided(vec![invalid()])
        };
        assert_eq!(decides(&omitted), (true, true));
        // `always` starts resources the folder gains later.
        let always = ProjectTrustView {
            policy: DefaultProjectTrust::Always,
            ..undecided(Vec::new())
        };
        assert_eq!(decides(&always), (true, true));
        // The chat's decision of the other kind is replaced.
        let approved = ProjectTrustView {
            session_grant: Some(true),
            ..undecided(Vec::new())
        };
        assert_eq!(decides(&approved), (false, true));
        let refused = ProjectTrustView {
            session_grant: Some(false),
            ..undecided(Vec::new())
        };
        assert_eq!(decides(&refused), (true, false));

        // Valid resources: --approve always decides, and --no-approve
        // unless a saved decision or the chat's own keeps the folder
        // untrusted.
        let new = || vec![resource(ResourceTrustState::New)];
        assert_eq!(decides(&undecided(new())), (true, true));
        let never = ProjectTrustView {
            policy: DefaultProjectTrust::Never,
            ..view(DecisionSource::Policy, false, new())
        };
        assert_eq!(decides(&never), (true, true));
        assert_eq!(
            decides(&view(DecisionSource::Policy, true, new())),
            (true, true)
        );
        let ancestor = DecisionSource::Inherited { path: "/".into() };
        assert_eq!(decides(&view(ancestor.clone(), true, new())), (true, true));
        assert_eq!(decides(&view(ancestor, false, new())), (true, false));
        assert_eq!(
            decides(&denied(vec![resource(ResourceTrustState::Disabled)])),
            (true, false)
        );
        let own = ProjectTrustView {
            session_grant: Some(false),
            ..view(DecisionSource::Grant, false, new())
        };
        assert_eq!(decides(&own), (true, false));
        // A trusted grant that a newer untrusted record replaced is
        // replaced in turn, so that removing the record cannot bring it
        // back.
        let replaced = ProjectTrustView {
            session_grant: Some(true),
            ..denied(new())
        };
        assert_eq!(decides(&replaced), (true, true));
    }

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
            turn_preferences: None,
            session_id: SessionId::new(),
            display: DisplayProfile {
                model: preferences
                    .model
                    .clone()
                    .unwrap_or_else(|| "qwen4-abliterated".into()),
                thinking: "high".into(),
                context_tokens: 65_536,
                automatic_compaction: true,
                context_policy: None,
            },
            preferences,
            models: catalog(),
            context_limit: 65_536,
            context_choices: vec![65_536],
            context_reason: String::new(),
            context_hint: String::new(),
            context_conservative: false,
            default_thinking: Some(ReasoningLevel::High),
            thinking_default: Some("high".into()),
            switch_thinking: Default::default(),
            switch_effort: Default::default(),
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
            thinking_change(
                ThinkingLevel::parse(level).unwrap(),
                Some(model),
                &chat,
                false,
            )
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
            thinking: Some(ThinkingLevel::Off),
            scope: None,
        };
        assert_eq!(
            choice.change(&chat, false),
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
            thinking: thinking.map(|level| ThinkingLevel::parse(level).unwrap()),
            scope: None,
        }
    }

    #[test]
    fn thinking_flags_beat_the_suffix_and_errors_use_the_upstream_text() {
        let catalog = ChatModelCatalog {
            models: catalog(),
            default_model: None,
        };
        let resolve =
            |provider, model, thinking| request(provider, model, thinking).resolve(&catalog);
        assert_eq!(
            resolve(None, Some("standard:low"), None),
            (
                ModelChoice {
                    model: Some("qwen4-standard".into()),
                    thinking: Some(ThinkingLevel::Low),
                    scope: None,
                },
                Vec::new()
            )
        );
        assert_eq!(
            resolve(None, Some("standard:low"), Some("max")).0.thinking,
            Some(ThinkingLevel::Max)
        );
        // --thinking alone applies to the chat's current model.
        assert_eq!(
            resolve(None, None, Some("medium")).0,
            ModelChoice {
                model: None,
                thinking: Some(ThinkingLevel::Medium),
                scope: None,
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
            request(None, Some("qwen"), None)
                .resolve(&ChatModelCatalog::default())
                .1,
            [Diagnostic::error(model_select::NO_MODELS)]
        );
        // An empty --model chooses nothing.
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
        let choice = |model: Option<&str>, thinking: Option<ThinkingLevel>| ModelChoice {
            model: model.map(Into::into),
            thinking,
            scope: None,
        };
        assert_eq!(
            choice(None, None).change(&state(saved.clone()), false),
            None
        );
        // `medium` clamps up to `high`, which the chat already has.
        assert_eq!(
            choice(Some("qwen4-standard"), Some(ThinkingLevel::Medium))
                .change(&state(saved.clone()), false),
            None
        );
        assert_eq!(
            choice(None, Some(ThinkingLevel::Max)).change(&state(saved.clone()), false),
            Some(ChatModelChange::Thinking(ReasoningLevel::Xhigh))
        );
        assert_eq!(
            choice(Some("qwen4-abliterated"), Some(ThinkingLevel::Minimal))
                .change(&state(saved.clone()), false),
            Some(ChatModelChange::Batch(vec![
                ChatModelChange::Model("qwen4-abliterated".into()),
                ChatModelChange::Thinking(ReasoningLevel::Low),
            ]))
        );
        // A model without levels takes none.
        assert_eq!(
            choice(Some("plain"), Some(ThinkingLevel::High)).change(&state(saved.clone()), false),
            Some(ChatModelChange::Model("plain".into()))
        );
        // The level is clamped to the chosen model, not the chat's current
        // one: `low` exists on qwen4-standard, but plain takes no level.
        assert_eq!(
            choice(Some("plain"), Some(ThinkingLevel::Low)).change(&state(saved.clone()), false),
            Some(ChatModelChange::Model("plain".into()))
        );
        // `max` would be `xhigh` on qwen4-standard but is `off` on off-only.
        assert_eq!(
            choice(Some("off-only"), Some(ThinkingLevel::Max)).change(&state(saved.clone()), false),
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
            choice(Some("qwen4-standard"), Some(ThinkingLevel::High))
                .change(&state(off_only.clone()), false),
            Some(ChatModelChange::Batch(vec![
                ChatModelChange::Model("qwen4-standard".into()),
                ChatModelChange::Thinking(ReasoningLevel::High),
            ]))
        );
        // Without a chosen model, the chat's current one decides.
        assert_eq!(
            choice(None, Some(ThinkingLevel::High)).change(&state(off_only), false),
            None
        );
        // A model switch carries the level the chat already has, so a level
        // saved for the new model does not replace it.
        assert_eq!(
            choice(Some("qwen4-abliterated"), Some(ThinkingLevel::High))
                .change(&state(saved.clone()), false),
            Some(ChatModelChange::Batch(vec![
                ChatModelChange::Model("qwen4-abliterated".into()),
                ChatModelChange::Thinking(ReasoningLevel::High),
            ]))
        );
        // A chat following the daemon default still saves an explicit choice.
        assert_eq!(
            choice(Some("qwen4-abliterated"), Some(ThinkingLevel::High))
                .change(&state(ChatModelPreferences::default()), false),
            Some(ChatModelChange::Batch(vec![
                ChatModelChange::Model("qwen4-abliterated".into()),
                ChatModelChange::Thinking(ReasoningLevel::High),
            ]))
        );
    }

    fn strings(entries: &[&str]) -> Vec<String> {
        entries.iter().map(|entry| (*entry).to_owned()).collect()
    }

    /// Resolves `--models` alone over `models`, with the warnings as
    /// printed.
    fn scoped(
        models: Vec<ChatModel>,
        patterns: &[&str],
        default_model: Option<&str>,
    ) -> (Option<ModelScope>, Vec<String>) {
        let request = ModelRequest {
            scope: Some(strings(patterns)),
            ..ModelRequest::default()
        };
        let catalog = ChatModelCatalog {
            models,
            default_model: default_model.map(Into::into),
        };
        let (choice, diagnostics) = request.resolve(&catalog);
        assert_eq!(choice.model, None);
        (
            choice.scope,
            diagnostics.iter().map(ToString::to_string).collect(),
        )
    }

    #[test]
    fn a_scope_keeps_each_model_once_and_starts_on_the_default_model_it_holds() {
        let (scope, warnings) = scoped(
            catalog(),
            &["standard:low", "qwen4*", "nosuch", "plain:max"],
            Some("qwen4-abliterated"),
        );
        assert_eq!(warnings, ["Warning: No models match pattern \"nosuch\""]);
        assert_eq!(
            scope,
            Some(ModelScope {
                models: strings(&["qwen4-standard", "qwen4-abliterated", "plain"]),
                thinking: BTreeMap::from([
                    ("qwen4-standard".into(), ThinkingLevel::Low),
                    ("plain".into(), ThinkingLevel::Max),
                ]),
                start: Some("qwen4-abliterated".into()),
            })
        );
        // Without the default model in scope, the first scoped model.
        let (scope, _) = scoped(catalog(), &["plain", "standard"], Some("qwen4-abliterated"));
        assert_eq!(scope.unwrap().start.as_deref(), Some("plain"));
        let (scope, _) = scoped(catalog(), &["off-only"], None);
        assert_eq!(scope.unwrap().start.as_deref(), Some("off-only"));
        // Patterns that match nothing leave the saved scope alone.
        let (scope, warnings) = scoped(catalog(), &["nosuch*"], Some("plain"));
        assert_eq!(scope, None);
        assert_eq!(warnings, ["Warning: No models match pattern \"nosuch*\""]);
        // A flag without patterns gives an empty scope, which clears it.
        assert_eq!(
            scoped(catalog(), &[], None),
            (Some(ModelScope::default()), Vec::new())
        );
        // One ID on two providers is scoped once, with its level.
        let (scope, warnings) = scoped(
            vec![
                model("oMLX", "qwen4-standard", &QWEN),
                model("llama.cpp", "qwen4-standard", &QWEN),
            ],
            &["qwen4-standard:high"],
            None,
        );
        assert_eq!(
            warnings,
            [
                "Warning: Pattern \"qwen4-standard:high\" matches several providers: llama.cpp, oMLX. Use provider/id to choose one."
            ]
        );
        assert_eq!(
            scope,
            Some(ModelScope {
                models: strings(&["qwen4-standard"]),
                thinking: BTreeMap::from([("qwen4-standard".into(), ThinkingLevel::High)]),
                start: Some("qwen4-standard".into()),
            })
        );
    }

    #[test]
    fn the_scope_warnings_come_before_the_model_flags_diagnostics() {
        let request = ModelRequest {
            provider: Some("omlx".into()),
            scope: Some(strings(&["nosuch"])),
            ..ModelRequest::default()
        };
        let catalog = ChatModelCatalog {
            models: catalog(),
            default_model: None,
        };
        assert_eq!(
            request
                .resolve(&catalog)
                .1
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            [
                "Warning: No models match pattern \"nosuch\"",
                "Error: --provider requires --model (for example: --provider omlx --model <pattern>)",
            ]
        );
        let setup = ChatSetup {
            models: ModelRequest {
                scope: Some(Vec::new()),
                ..ModelRequest::default()
            },
            ..ChatSetup::default()
        };
        assert!(!setup.needs_catalog());
        let setup = ChatSetup {
            models: ModelRequest {
                scope: Some(strings(&["a"])),
                ..ModelRequest::default()
            },
            ..ChatSetup::default()
        };
        assert!(setup.needs_catalog());
    }

    #[test]
    fn a_scope_starts_only_a_chat_without_history_on_its_model() {
        use ChatModelChange::*;
        let scope = ModelScope {
            models: strings(&["qwen4-standard", "plain"]),
            thinking: BTreeMap::from([("qwen4-standard".into(), ThinkingLevel::Medium)]),
            start: Some("qwen4-standard".into()),
        };
        let choice = ModelChoice {
            scope: Some(scope.clone()),
            ..ModelChoice::default()
        };
        let saved = ChatModelPreferences {
            revision: 2,
            thinking: Some(ReasoningLevel::Low),
            ..ChatModelPreferences::default()
        };
        let set_scope = || {
            vec![
                Scope(scope.models.clone()),
                ScopedThinking(scope.thinking.clone()),
            ]
        };
        // The start's level, `medium`, clamps up to `high`.
        assert_eq!(
            choice.change(&state(saved.clone()), true),
            Some(Batch(
                [
                    set_scope(),
                    vec![
                        Model("qwen4-standard".into()),
                        Thinking(ReasoningLevel::High)
                    ]
                ]
                .concat()
            ))
        );
        // A chat with history keeps its model and level.
        assert_eq!(
            choice.change(&state(saved.clone()), false),
            Some(Batch(set_scope()))
        );
        // --thinking beats the start's level.
        let thinking = ModelChoice {
            thinking: Some(ThinkingLevel::Off),
            ..choice.clone()
        };
        assert_eq!(
            thinking.change(&state(saved.clone()), true),
            Some(Batch(
                [
                    set_scope(),
                    vec![
                        Model("qwen4-standard".into()),
                        Thinking(ReasoningLevel::Off)
                    ]
                ]
                .concat()
            ))
        );
        // --model beats the start, and the start's level does not follow it.
        let model = ModelChoice {
            model: Some("plain".into()),
            ..choice.clone()
        };
        assert_eq!(
            model.change(&state(saved.clone()), true),
            Some(Batch([set_scope(), vec![Model("plain".into())]].concat()))
        );
        // What the chat already has is not sent again.
        let repeated = ChatModelPreferences {
            revision: 3,
            model: Some("qwen4-standard".into()),
            thinking: Some(ReasoningLevel::High),
            scoped_models: scope.models.clone(),
            scoped_thinking: scope.thinking.clone(),
            ..ChatModelPreferences::default()
        };
        assert_eq!(choice.change(&state(repeated.clone()), true), None);
        // A scope without levels clears the levels saved with the same models.
        let without_levels = ModelChoice {
            scope: Some(ModelScope {
                thinking: BTreeMap::new(),
                ..scope.clone()
            }),
            ..ModelChoice::default()
        };
        assert_eq!(
            without_levels.change(&state(repeated.clone()), false),
            Some(ScopedThinking(BTreeMap::new()))
        );
        // An empty scope clears the scope and its levels, and leaves even a
        // chat without history on its model and level; `--thinking` still
        // applies.
        let cleared = ModelChoice {
            scope: Some(ModelScope::default()),
            ..ModelChoice::default()
        };
        assert_eq!(
            cleared.change(&state(repeated.clone()), true),
            Some(Batch(vec![
                Scope(Vec::new()),
                ScopedThinking(BTreeMap::new())
            ]))
        );
        assert_eq!(cleared.change(&state(saved.clone()), true), None);
        let cleared_with_level = ModelChoice {
            thinking: Some(ReasoningLevel::Xhigh.into()),
            ..cleared
        };
        assert_eq!(
            cleared_with_level.change(&state(repeated), true),
            Some(Batch(vec![
                Scope(Vec::new()),
                ScopedThinking(BTreeMap::new()),
                Thinking(ReasoningLevel::Xhigh)
            ]))
        );
    }

    /// A resumed session keeps its own level when `--model` gives none, so
    /// a model switch without a chosen level carries the chat's own level,
    /// clamped to the new model, and a saved level does not replace it.
    #[test]
    fn a_model_without_a_level_carries_the_chat_level() {
        let choice = |model: &str| ModelChoice {
            model: Some(model.into()),
            thinking: None,
            scope: None,
        };
        let own = |model: Option<&str>, level| ChatModelPreferences {
            revision: 3,
            model: model.map(Into::into),
            thinking: Some(level),
            ..ChatModelPreferences::default()
        };
        // The chat follows the daemon default, which is the named model.
        assert_eq!(
            choice("qwen4-abliterated").change(&state(own(None, ReasoningLevel::Xhigh)), false),
            Some(ChatModelChange::Batch(vec![
                ChatModelChange::Model("qwen4-abliterated".into()),
                ChatModelChange::Thinking(ReasoningLevel::Xhigh),
            ]))
        );
        assert_eq!(
            choice("qwen4-standard").change(
                &state(own(Some("qwen4-abliterated"), ReasoningLevel::Low)),
                false
            ),
            Some(ChatModelChange::Batch(vec![
                ChatModelChange::Model("qwen4-standard".into()),
                ChatModelChange::Thinking(ReasoningLevel::Low),
            ]))
        );
        // Clamped to the model's levels; a model without levels takes none.
        assert_eq!(
            choice("off-only").change(&state(own(None, ReasoningLevel::Xhigh)), false),
            Some(ChatModelChange::Batch(vec![
                ChatModelChange::Model("off-only".into()),
                ChatModelChange::Thinking(ReasoningLevel::Off),
            ]))
        );
        assert_eq!(
            choice("plain").change(&state(own(None, ReasoningLevel::Xhigh)), false),
            Some(ChatModelChange::Model("plain".into()))
        );
        // Without a switch nothing changes, and a chat without its own level
        // follows the saved levels for the new model.
        assert_eq!(
            choice("qwen4-standard").change(
                &state(own(Some("qwen4-standard"), ReasoningLevel::Xhigh)),
                false
            ),
            None
        );
        assert_eq!(
            choice("qwen4-standard").change(&state(ChatModelPreferences::default()), false),
            Some(ChatModelChange::Model("qwen4-standard".into()))
        );
    }

    /// A switch to a Claude or Codex model without `--thinking` carries no
    /// effort, as `/model` and Ctrl+P carry none: the chat's own level would
    /// replace the chat's effort, the one `[thinking.models]` saves or the
    /// model's default.
    #[test]
    fn a_switch_to_an_external_model_does_not_carry_the_chat_level() {
        let claude = external("claude/opus", &["low", "medium", "high", "xhigh", "max"]);
        let codex = external("codex/gpt", &["none", "low", "medium", "high", "xhigh"]);
        for level in [ReasoningLevel::High, ReasoningLevel::Off] {
            let mut chat = state(ChatModelPreferences {
                revision: 3,
                model: Some("qwen4-standard".into()),
                thinking: Some(level),
                effort: Some("medium".into()),
                ..ChatModelPreferences::default()
            });
            chat.models.extend([claude.clone(), codex.clone()]);
            for model in ["claude/opus", "codex/gpt"] {
                let choice = ModelChoice {
                    model: Some(model.into()),
                    thinking: None,
                    scope: None,
                };
                assert_eq!(
                    choice.change(&chat, false),
                    Some(ChatModelChange::Model(model.into())),
                    "{model} from {level:?}"
                );
            }
            // `--thinking` still chooses the effort.
            let choice = ModelChoice {
                model: Some("claude/opus".into()),
                thinking: Some(ThinkingLevel::High),
                scope: None,
            };
            assert_eq!(
                choice.change(&chat, false),
                Some(ChatModelChange::Batch(vec![
                    ChatModelChange::Model("claude/opus".into()),
                    ChatModelChange::Effort(Some("high".into())),
                ]))
            );
        }
    }
}
