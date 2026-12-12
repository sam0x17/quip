//! Applies a process's model flags, chat name and project trust flags to the
//! chats it opens: `--provider`, `--model`, `--thinking` and `--name` apply
//! to a new session, and `--approve` or `--no-approve` to every chat.
//!
//! The flags resolve once against the daemon's catalog, before any chat
//! exists, so a bad `--model` fails without leaving an empty chat behind.
//! Each chat then gets one chat-model change for what differs from its saved
//! preferences: a model and a level travel together in one batch, so they
//! apply as one revision.

use crate::{Client, Result, RuntimeError, model_select};
use quip_types::{
    ChatModel, ChatModelChange, ChatModelState, ChatModelUpdate, ClientAction, Command,
    CommandRequest, DecisionSource, DefaultProjectTrust, ErrorCode, ProjectTrustChoice,
    ProjectTrustUpdate, ProjectTrustView, ProtocolError, ResourceTrustState, ServerResult,
    SessionId, ThinkingLevel,
};

/// `--provider`, `--model` and `--thinking` as given.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModelRequest {
    pub provider: Option<String>,
    /// A pattern, `provider/id`, or either with a `:<level>` suffix.
    pub model: Option<String>,
    pub thinking: Option<ThinkingLevel>,
}

/// What one process applies to the chats it opens.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChatSetup {
    pub models: ModelRequest,
    /// Applied once, to the first chat, as `--name` is.
    pub name: Option<String>,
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

/// The model and level the flags chose.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModelChoice {
    pub model: Option<String>,
    pub thinking: Option<ThinkingLevel>,
}

impl ModelRequest {
    /// Chooses a model and level from the daemon's catalog, as the upstream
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
    /// or to the chat's current one without a choice; a
    /// model without levels takes none. A model change carries the level
    /// even when the chat has it, because a model switch without one takes
    /// the saved level for the new model. Without a chosen level a switch
    /// to a local model carries the chat's own, as a resumed session keeps
    /// its level when `--model` gives none; a chat without one follows the
    /// saved levels. A switch to a Claude or Codex model carries no level the
    /// flags did not choose, so the chat uses its own effort when the model
    /// offers it, else the one `[thinking.models]` saves, else the model's
    /// default, as after `/model`.
    pub fn change(&self, state: &ChatModelState) -> Option<ChatModelChange> {
        let mut changes = Vec::new();
        if let Some(id) = &self.model
            && state.preferences.model.as_ref() != Some(id)
        {
            changes.push(ChatModelChange::Model(id.clone()));
        }
        let switching = !changes.is_empty();
        let id = self.model.as_deref().unwrap_or(&state.display.model);
        let model = state.models.iter().find(|candidate| candidate.id == id);
        let own = state
            .preferences
            .thinking
            .filter(|_| switching && model.is_some_and(|model| model.external.is_none()));
        if let Some(change) = self
            .thinking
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
    pub models: ModelChoice,
    pub name: Option<String>,
    /// As [`ChatSetup::approve`].
    pub approve: Option<bool>,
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
            approve: setup.approve,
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
    if let Some(trusted) = setup.approve {
        apply_trust(client, session_id, trusted).await?;
    }
    Ok(())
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
            thinking: thinking.map(|level| ThinkingLevel::parse(level).unwrap()),
        }
    }

    #[test]
    fn thinking_flags_beat_the_suffix_and_errors_use_the_upstream_text() {
        let catalog = catalog();
        let resolve =
            |provider, model, thinking| request(provider, model, thinking).resolve(&catalog);
        assert_eq!(
            resolve(None, Some("standard:low"), None),
            (
                ModelChoice {
                    model: Some("qwen4-standard".into()),
                    thinking: Some(ThinkingLevel::Low),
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
        };
        assert_eq!(choice(None, None).change(&state(saved.clone())), None);
        // `medium` clamps up to `high`, which the chat already has.
        assert_eq!(
            choice(Some("qwen4-standard"), Some(ThinkingLevel::Medium))
                .change(&state(saved.clone())),
            None
        );
        assert_eq!(
            choice(None, Some(ThinkingLevel::Max)).change(&state(saved.clone())),
            Some(ChatModelChange::Thinking(ReasoningLevel::Xhigh))
        );
        assert_eq!(
            choice(Some("qwen4-abliterated"), Some(ThinkingLevel::Minimal))
                .change(&state(saved.clone())),
            Some(ChatModelChange::Batch(vec![
                ChatModelChange::Model("qwen4-abliterated".into()),
                ChatModelChange::Thinking(ReasoningLevel::Low),
            ]))
        );
        // A model without levels takes none.
        assert_eq!(
            choice(Some("plain"), Some(ThinkingLevel::High)).change(&state(saved.clone())),
            Some(ChatModelChange::Model("plain".into()))
        );
        // The level is clamped to the chosen model, not the chat's current
        // one: `low` exists on qwen4-standard, but plain takes no level.
        assert_eq!(
            choice(Some("plain"), Some(ThinkingLevel::Low)).change(&state(saved.clone())),
            Some(ChatModelChange::Model("plain".into()))
        );
        // `max` would be `xhigh` on qwen4-standard but is `off` on off-only.
        assert_eq!(
            choice(Some("off-only"), Some(ThinkingLevel::Max)).change(&state(saved.clone())),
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
                .change(&state(off_only.clone())),
            Some(ChatModelChange::Batch(vec![
                ChatModelChange::Model("qwen4-standard".into()),
                ChatModelChange::Thinking(ReasoningLevel::High),
            ]))
        );
        // Without a chosen model, the chat's current one decides.
        assert_eq!(
            choice(None, Some(ThinkingLevel::High)).change(&state(off_only)),
            None
        );
        // A model switch carries the level the chat already has, so a level
        // saved for the new model does not replace it.
        assert_eq!(
            choice(Some("qwen4-abliterated"), Some(ThinkingLevel::High))
                .change(&state(saved.clone())),
            Some(ChatModelChange::Batch(vec![
                ChatModelChange::Model("qwen4-abliterated".into()),
                ChatModelChange::Thinking(ReasoningLevel::High),
            ]))
        );
        // A chat following the daemon default still saves an explicit choice.
        assert_eq!(
            choice(Some("qwen4-abliterated"), Some(ThinkingLevel::High))
                .change(&state(ChatModelPreferences::default())),
            Some(ChatModelChange::Batch(vec![
                ChatModelChange::Model("qwen4-abliterated".into()),
                ChatModelChange::Thinking(ReasoningLevel::High),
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
        };
        let own = |model: Option<&str>, level| ChatModelPreferences {
            revision: 3,
            model: model.map(Into::into),
            thinking: Some(level),
            ..ChatModelPreferences::default()
        };
        // The chat follows the daemon default, which is the named model.
        assert_eq!(
            choice("qwen4-abliterated").change(&state(own(None, ReasoningLevel::Xhigh))),
            Some(ChatModelChange::Batch(vec![
                ChatModelChange::Model("qwen4-abliterated".into()),
                ChatModelChange::Thinking(ReasoningLevel::Xhigh),
            ]))
        );
        assert_eq!(
            choice("qwen4-standard")
                .change(&state(own(Some("qwen4-abliterated"), ReasoningLevel::Low))),
            Some(ChatModelChange::Batch(vec![
                ChatModelChange::Model("qwen4-standard".into()),
                ChatModelChange::Thinking(ReasoningLevel::Low),
            ]))
        );
        // Clamped to the model's levels; a model without levels takes none.
        assert_eq!(
            choice("off-only").change(&state(own(None, ReasoningLevel::Xhigh))),
            Some(ChatModelChange::Batch(vec![
                ChatModelChange::Model("off-only".into()),
                ChatModelChange::Thinking(ReasoningLevel::Off),
            ]))
        );
        assert_eq!(
            choice("plain").change(&state(own(None, ReasoningLevel::Xhigh))),
            Some(ChatModelChange::Model("plain".into()))
        );
        // Without a switch nothing changes, and a chat without its own level
        // follows the saved levels for the new model.
        assert_eq!(
            choice("qwen4-standard")
                .change(&state(own(Some("qwen4-standard"), ReasoningLevel::Xhigh))),
            None
        );
        assert_eq!(
            choice("qwen4-standard").change(&state(ChatModelPreferences::default())),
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
                };
                assert_eq!(
                    choice.change(&chat),
                    Some(ChatModelChange::Model(model.into())),
                    "{model} from {level:?}"
                );
            }
            // `--thinking` still chooses the effort.
            let choice = ModelChoice {
                model: Some("claude/opus".into()),
                thinking: Some(ThinkingLevel::High),
            };
            assert_eq!(
                choice.change(&chat),
                Some(ChatModelChange::Batch(vec![
                    ChatModelChange::Model("claude/opus".into()),
                    ChatModelChange::Effort(Some("high".into())),
                ]))
            );
        }
    }
}
