//! Models the user's Claude Code configuration serves, per chat (EP §3.3,
//! §5.6, §7).
//!
//! Each chat resolves with its own environment snapshot and working
//! directory, as a `claude` process started there would. Resolutions are
//! cached by snapshot, directory and `[providers]` settings for a short
//! while, so a changed Claude Code settings file applies within
//! [`RESOLUTION_TTL`] and a changed Quip setting or a refreshed snapshot (a
//! new environment id) at once. Every route builds on one HTTP client per
//! resolution and one [`EndpointMemory`] per endpoint key, and takes a
//! permit from the provider's own semaphore, separate from local admission.
//!
//! A credential command (`apiKeyHelper`, the `ant` token, a Codex `[auth]`
//! command) is shared through the daemon's [`CredentialCache`], so every
//! resolution and chat whose command is the same reuses one value within
//! its refresh interval and runs one process at a time, and a chat's
//! redactor knows every value the command printed lately (EP §4.2.5, §10.3).
//!
//! An Anthropic profile on disk counts only once `claude auth status
//! --json` names no claude.ai login ([`profile`], EP §4.2.4 step 3); that
//! answer is kept for ten minutes per binary, config dir and environment.
//!
//! A login the Messages API can't take, such as a Claude subscription, goes
//! through the Claude-session transport when its rule says so
//! ([`claude_session`], CT §3): one `claude -p` per model request.

pub(crate) mod checks;
pub(crate) mod claude_session;
pub(crate) mod codex;
pub(crate) mod codex_pipe;
pub(crate) mod codex_report;
pub(crate) mod gateway;
pub(crate) mod notices;
pub(crate) mod profile;
pub(crate) mod report;
pub(crate) mod rows;

use super::*;
use crate::ephemeral::EphemeralChat;
use crate::settings::{
    CacheTtlSetting, ClaudeProviderSettings, MINIMUM_CLAUDE_CONTEXT, ProviderEnabled,
    ProvidersSettings, ThinkingDisplaySetting,
};
use quip_agent::secrets::Credentials;
use quip_agent::{
    compaction::{CompactionPolicy, ContextOverrides},
    context::{ContextEstimator, ExternalChatState, ExternalEstimator, SystemState},
    executor::{InferenceRoute, Routing},
};
use quip_external_config::{
    EnvView, Platform, RealFs,
    claude::{
        self as claude_config,
        auth_status::AuthStatus,
        credentials::{self, Billing as ClaudeBilling, ClaudeConfig, Verdict},
        knobs::{self, CacheTtl, Knobs},
        models::{self, ApiWindow, ResolvedClaudeModel},
        transport::{self as claude_transport, LoginKind, TransportChoice},
        windows::{self, AUTOCOMPACT_BUFFER, ContextDefaultSource},
    },
    codex::login::LoginState as CodexLoginState,
    command::{CommandCredential, CredentialCache},
    guidance::{CLAUDE_NO_USABLE_CREDENTIAL, CLAUDE_SESSION_OFF},
};
use quip_models::{
    ModelProvider,
    external::http::{HttpPlan, WaitNotice},
    wire::{
        anthropic::{
            AnthropicProvider, AnthropicSettings, UNKNOWN_API_WINDOW,
            memory::EndpointMemory,
            model::{ModelTraits, ThinkingDisplay},
        },
        claude_session as session_wire,
        responses::ResponsesMemory,
    },
};
use quip_types::{
    Billing, CapacitySource, CredentialSlot, EffortOption, ExternalModelInfo, ExternalProviderId,
    ModelContext, ProviderState, ProviderStatus, TargetCapacity, TokenCounter,
};
use std::collections::HashMap;
use std::ffi::OsString;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, Weak};
use std::time::{Duration, Instant};

/// How long a resolution is reused before Claude Code's files are read again.
pub(crate) const RESOLUTION_TTL: Duration = Duration::from_secs(15);

/// The reserved id prefix of Claude models.
pub(crate) const CLAUDE_PREFIX: &str = "claude/";

/// Room for the next prompt and the first reply when fitting a conversation
/// to a Claude model (interchange S12).
// `allow`, not `expect`: Rust 1.100 reports this constant of a dead
// function as dead, and Rust 1.89 does not.
#[cfg_attr(not(test), allow(dead_code, reason = "used by target_capacity"))]
const FIRST_TURN_TOKENS: u64 = 16_000;

/// Where a chat resolves: its snapshot and working directory.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ChatEnvironmentKey {
    snapshot: SnapshotKey,
    cwd: PathBuf,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum SnapshotKey {
    Stored(EnvironmentId),
    /// An ephemeral chat keeps its snapshot in memory.
    Ephemeral(SessionId, SessionId),
}

/// A chat's environment snapshot and working directory.
#[derive(Clone)]
pub(crate) struct ChatEnvironment {
    key: ChatEnvironmentKey,
    variables: Arc<[(OsString, OsString)]>,
    /// An ephemeral chat, whose provider state goes once it closes.
    owner: Option<Weak<EphemeralChat>>,
}

impl ChatEnvironment {
    pub(crate) fn stored(
        id: EnvironmentId,
        cwd: PathBuf,
        variables: Vec<(OsString, OsString)>,
    ) -> Self {
        Self {
            key: ChatEnvironmentKey {
                snapshot: SnapshotKey::Stored(id),
                cwd,
            },
            variables: variables.into(),
            owner: None,
        }
    }

    /// An ephemeral chat's environment, kept in memory with the chat.
    pub(crate) fn ephemeral(chat: &Arc<EphemeralChat>, cwd: PathBuf) -> Self {
        Self {
            key: ChatEnvironmentKey {
                snapshot: SnapshotKey::Ephemeral(chat.id, chat.lifetime),
                cwd,
            },
            variables: chat.environment.clone().into(),
            owner: Some(Arc::downgrade(chat)),
        }
    }

    pub(super) fn checkpoint_environment(&self) -> (&Path, &[(OsString, OsString)]) {
        (&self.key.cwd, &self.variables)
    }

    fn view(&self) -> EnvView {
        EnvView::from_vars(self.variables.iter().cloned())
    }
}

/// Keep CLI and agent aliases on the same configured wire ids. An
/// override excluded from this chat's list must not select another model.
fn claude_aliases(config: &ClaudeConfig, listed: &[ClaudeModel]) -> Vec<(String, String)> {
    ["default", "opus", "opusplan", "sonnet", "haiku", "fable"]
        .into_iter()
        .filter_map(|alias| {
            let (wire, _, one_m) = models::resolve_alias(alias, &config.env);
            let mut same = listed
                .iter()
                .filter(|model| model.external().wire_model == wire);
            let found = same
                .clone()
                .find(|model| model.row.id.ends_with(models::ONE_M_SUFFIX) == one_m)
                .or_else(|| same.next())?;
            Some((alias.to_owned(), found.row.id.clone()))
        })
        .collect()
}

/// One Claude model a chat can select.
pub(crate) struct ClaudeModel {
    pub(crate) row: ChatModel,
    traits: ModelTraits,
    knobs: Knobs,
    api_window: u64,
}

impl ClaudeModel {
    fn context(&self) -> &ModelContext {
        self.row
            .context
            .as_ref()
            .expect("Claude rows carry their context")
    }

    fn external(&self) -> &ExternalModelInfo {
        self.row
            .external
            .as_ref()
            .expect("Claude rows carry their provider details")
    }

    /// The chat's ceiling on this model: its stored choice, else the
    /// default, clamped to the choices (EP §6.4).
    pub(crate) fn ceiling(&self, preferences: &ChatModelPreferences) -> u64 {
        self.context()
            .effective(preferences.context_by_model.get(&self.row.id).copied())
    }

    /// The chat's effort when this model offers it; `None` uses the model's
    /// default.
    pub(crate) fn effort(&self, preferences: &ChatModelPreferences) -> Option<String> {
        preferences
            .effort
            .clone()
            .filter(|effort| self.external().offers_effort(effort))
    }

    /// The policy a chat's requests on this model use (EP §5.7): Claude
    /// Code compacts 33,000 tokens below the window. A window under
    /// [`MINIMUM_CLAUDE_CONTEXT`], which only an unknown model's
    /// `CLAUDE_CODE_MAX_CONTEXT_TOKENS` can give, would leave almost nothing
    /// below that, so it uses Quip's own trigger. A route applies the turn's
    /// `[context]` settings with [`CompactionPolicy::with_overrides`].
    pub(crate) fn policy(&self, ceiling: u64) -> Option<CompactionPolicy> {
        if ceiling < MINIMUM_CLAUDE_CONTEXT {
            return CompactionPolicy::for_capacity(ceiling, self.traits.max_output).ok();
        }
        CompactionPolicy::for_external(
            ceiling,
            self.traits.max_output,
            ceiling.saturating_sub(AUTOCOMPACT_BUFFER),
            ContextOverrides::default(),
        )
        .ok()
    }

    /// The policies at this model's context choices above `ceiling`, which
    /// a ceiling shortfall suggests from.
    fn larger_policies(&self, ceiling: u64) -> Vec<CompactionPolicy> {
        self.context()
            .choices
            .iter()
            .filter(|choice| **choice > ceiling)
            .filter_map(|choice| self.policy(*choice))
            .collect()
    }

    /// What a conversation fitted to this model may fill (interchange S12,
    /// as a provider-side helper): the compaction trigger at the chat's
    /// ceiling, less the fixed prompt and tool costs under the Claude
    /// counter and room for the first turn.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "imports onto Claude chats size with it in slice 1.6"
        )
    )]
    pub(crate) fn target_capacity(
        &self,
        ceiling: u64,
        system: &SystemState,
    ) -> Option<TargetCapacity> {
        let policy = self.policy(ceiling)?;
        let estimator = ExternalEstimator::new(
            self.row.id.clone(),
            TokenCounter::ClaudeEstimate,
            Arc::default(),
        );
        Some(TargetCapacity {
            limit_tokens: policy.trigger_tokens(),
            overhead_tokens: estimator.fixed_costs(system).total(),
            first_turn_tokens: FIRST_TURN_TOKENS,
            item_cap: None,
            counter: TokenCounter::ClaudeEstimate,
            image_tier: self.external().image_tier,
            source: CapacitySource::ChatCeiling,
        })
    }
}

/// How a ready Claude resolution reaches the model.
pub(crate) enum ClaudeTransport {
    /// The Messages API with the resolved credential.
    Direct(AnthropicProvider),
    /// One `claude -p` per model request (CT).
    Session(claude_session::SessionRoute),
}

/// A usable Claude endpoint and the models it lists for one chat.
pub(crate) struct ReadyClaude {
    transport: ClaudeTransport,
    /// The credential commands its slots run, on the daemon's cache.
    commands: Vec<CommandCredential>,
    pub(crate) models: Vec<ClaudeModel>,
    pub(crate) aliases: Vec<(String, String)>,
    /// The headers it fills and where their values come from, as labels.
    credentials: Vec<CredentialSlot>,
    /// The endpoint's host.
    host: String,
    /// Where a custom endpoint's refusal goes: the claude-session route
    /// for the same configuration ([`gateway`]).
    fallback: Option<Box<GatewayFallback>>,
}

/// The claude-session route that can serve a custom Claude endpoint's
/// chats once the endpoint refuses Quip's direct requests. Only what is
/// cheap is checked while resolving (the transport's rule and `claude` on
/// `PATH`); the route itself, which runs `claude --version`, is built when
/// the endpoint refuses a request, or here when a route is remembered.
pub(crate) struct GatewayFallback {
    key: gateway::RouteKey,
    config: Arc<ClaudeConfig>,
    view: EnvView,
    config_dir: PathBuf,
    config_label: String,
    plan: claude_transport::SessionPlan,
    billing: Billing,
    /// The remembered route and its session route: requests go to the
    /// session first.
    remembered: Option<(gateway::RememberedRoute, claude_session::SessionRoute)>,
}

/// The scope of the gateway fallback's one-time notice.
const GATEWAY_NOTICE_SCOPE: &str = "claude-gateway";

/// The one-time notice for `host`'s refusal, while no client has had it.
fn gateway_notice(offers: &notices::Offers, endpoint: &str, host: &str) -> Option<String> {
    // One notice per endpoint key: the key stands where a login's home
    // stands for the other notices.
    let home = std::path::PathBuf::from(format!("{GATEWAY_NOTICE_SCOPE}:{endpoint}"));
    let key = notices::NoticeKey {
        scope: GATEWAY_NOTICE_SCOPE,
        home: &home,
        kind: "refused",
        version: 1,
    };
    if !offers.due(&key) {
        return None;
    }
    let text = format!(
        "Claude gateway {host} refuses Quip's direct requests; using the claude CLI session instead."
    );
    offers.offer(&text, &key);
    Some(text)
}

/// A direct route's fallback: remembers whether the endpoint served Quip,
/// and builds a step on the claude-session route only once the endpoint
/// refused a request, remembering the route once that step answered.
struct RefusedGateway {
    providers: Arc<ExternalProviders>,
    resolution: Arc<ClaudeResolution>,
    session: SessionId,
    /// The chat's model, which the resolution lists.
    model: String,
    preferences: ChatModelPreferences,
    state: Arc<ExternalChatState>,
}

impl RefusedGateway {
    fn fallback(&self) -> Option<&GatewayFallback> {
        match &self.resolution.state {
            ClaudeState::Ready(ready) => ready.fallback.as_deref(),
            _ => None,
        }
    }
}

impl quip_models::wire::anthropic::RefusalFallback for RefusedGateway {
    fn served_before(&self) -> bool {
        self.fallback()
            .is_some_and(|fallback| self.providers.gateway.served_before(&fallback.key.endpoint))
    }

    fn served(&self) {
        if let Some(fallback) = self.fallback() {
            self.providers.gateway.served(&fallback.key);
        }
    }

    fn refused(&self, host: &str) -> Option<quip_models::wire::anthropic::RefusalRoute> {
        let fallback = self.fallback()?;
        let model = self.resolution.model(&self.model)?;
        let route = self
            .providers
            .fallback_route(fallback, &self.resolution.settings)?;
        let (provider, permit, mut session_notices) = self
            .providers
            .session_step(
                self.session,
                &self.resolution,
                &route,
                model,
                &self.preferences,
                &self.state,
            )
            .ok()?;
        #[cfg(test)]
        let provider = lock(&self.providers.refusal_step)
            .clone()
            .unwrap_or(provider);
        let routes = Arc::clone(&self.providers.gateway);
        let offers = Arc::clone(&self.providers.notices);
        let key = fallback.key.clone();
        let host = host.to_owned();
        Some(quip_models::wire::anthropic::RefusalRoute {
            provider,
            permit: Some(permit),
            answered: Box::new(move || {
                routes.remember(&key, &host);
                let mut notices: Vec<String> = gateway_notice(&offers, &key.endpoint, &host)
                    .into_iter()
                    .collect();
                notices.append(&mut session_notices);
                notices
            }),
        })
    }
}

/// Whether a chat's Claude configuration is usable.
pub(crate) enum ClaudeState {
    /// `enabled = "off"` (`claude.disabled`), or `auto` with nothing
    /// configured: the reason code and its guidance, which hold labels only.
    Disabled {
        code: &'static str,
        text: String,
    },
    /// Enabled but unusable: the reason code and its guidance, which hold
    /// labels only.
    Unavailable {
        code: &'static str,
        text: String,
    },
    Ready(Box<ReadyClaude>),
}

impl ClaudeState {
    /// Whether it was made while a `claude` query was still running
    /// ([`profile::RESOLVE_WAIT`]): the next look resolves again.
    fn is_checking(&self) -> bool {
        match self {
            Self::Disabled { code, .. } | Self::Unavailable { code, .. } => {
                quip_types::CHECKING_CODES.contains(code)
            }
            Self::Ready(_) => false,
        }
    }
}

/// What a chat's Claude configuration resolves to.
pub(crate) struct ClaudeResolution {
    pub(crate) state: ClaudeState,
    /// Every credential value the configuration holds, whatever the state
    /// and whether or not a request sends it, for the chat's redactor (EP
    /// §10.3), in a set that gives none back.
    credentials: Arc<Credentials>,
    /// The `[providers.claude]` settings it was made under, which its
    /// routes also read.
    settings: ClaudeProviderSettings,
    /// The sign-in epoch it was made under: a step refused for its login
    /// resolves again ([`claude_session::Sessions::epoch`]).
    epoch: u64,
    /// Made while `claude auth status` or `claude --version` was still
    /// running in the background ([`profile::RESOLVE_WAIT`]): the next look
    /// resolves again without waiting, and a request for a Claude model
    /// waits for it.
    pending: bool,
    /// The gateway memory's stamp it was made under: a remembered or
    /// forgotten route resolves again.
    routes: gateway::Stamp,
}

impl ClaudeResolution {
    fn new(
        state: ClaudeState,
        credentials: Credentials,
        settings: &ClaudeProviderSettings,
    ) -> Self {
        Self {
            state,
            credentials: Arc::new(credentials),
            settings: settings.clone(),
            epoch: 0,
            pending: false,
            routes: gateway::Stamp::default(),
        }
    }

    pub(crate) fn is_disabled(&self) -> bool {
        matches!(self.state, ClaudeState::Disabled { .. })
    }

    pub(crate) fn models(&self) -> &[ClaudeModel] {
        match &self.state {
            ClaudeState::Ready(ready) => &ready.models,
            ClaudeState::Disabled { .. } | ClaudeState::Unavailable { .. } => &[],
        }
    }

    pub(crate) fn model(&self, id: &str) -> Option<&ClaudeModel> {
        self.models().iter().find(|model| model.row.id == id)
    }

    /// The credential values a chat's redactor removes, with the values its
    /// credential commands printed lately.
    pub(crate) fn credentials(&self) -> Arc<Credentials> {
        match &self.state {
            ClaudeState::Ready(ready) if !ready.commands.is_empty() => {
                let mut credentials = (*self.credentials).clone();
                for command in &ready.commands {
                    credentials.extend(&command.redaction_credentials());
                }
                Arc::new(credentials)
            }
            _ => Arc::clone(&self.credentials),
        }
    }

    /// What `/login` and the model panel show for this chat: labels only.
    pub(crate) fn status(&self) -> ProviderStatus {
        let mut status = ProviderStatus {
            provider_id: ExternalProviderId::Claude,
            state: ProviderState::Disabled,
            code: String::new(),
            guidance: String::new(),
            credentials: Vec::new(),
            endpoint: String::new(),
            transport: None,
        };
        match &self.state {
            ClaudeState::Disabled { code, text } => {
                status.code = (*code).to_owned();
                status.guidance = text.clone();
            }
            ClaudeState::Unavailable { code, text } => {
                status.state = ProviderState::Unavailable;
                status.code = (*code).to_owned();
                status.guidance = text.clone();
            }
            ClaudeState::Ready(ready) => {
                status.state = ProviderState::Ready;
                status.credentials = ready.credentials.clone();
                status.endpoint = ready.host.clone();
                if let ClaudeTransport::Session(route) = &ready.transport {
                    status.transport = Some(route.status());
                }
                if let Some((_, route)) = ready
                    .fallback
                    .as_ref()
                    .and_then(|fallback| fallback.remembered.as_ref())
                {
                    status.transport = Some(ProviderTransport {
                        kind: GATEWAY_REFUSED.into(),
                        login: "claude CLI session (gateway refuses direct requests)".into(),
                        ..route.status()
                    });
                }
            }
        }
        status
    }

    /// Why a chat whose model is `id` cannot route, when it names a Claude
    /// model this resolution does not serve.
    pub(crate) fn unavailable(&self, id: &str) -> Option<String> {
        if !id.starts_with(CLAUDE_PREFIX) || self.model(id).is_some() {
            return None;
        }
        Some(match &self.state {
            ClaudeState::Disabled { code, .. } if *code == CLAUDE_OFF => {
                "provider_unavailable: claude.disabled. Claude models are \
                 off ([providers.claude] enabled); choose another model in /model."
                    .into()
            }
            // `auto` found nothing usable: say what, not that it is off.
            ClaudeState::Unavailable { code, text } | ClaudeState::Disabled { code, text } => {
                format!("provider_unavailable: {code}. {text}")
            }
            ClaudeState::Ready(_) => "provider_unavailable: claude.model_not_listed. The chat's \
                 Claude model is not listed by this Claude configuration; choose another model \
                 in /model."
                .into(),
        })
    }
}

struct Cached<R> {
    /// The live settings generation it was made under: any saved change
    /// resolves again at the next request.
    generation: u64,
    at: Instant,
    resolution: Arc<R>,
}

/// A transport's concurrency permits: one semaphore per [`PermitClass`], so
/// steps of a login that draws on a plan always share theirs, whatever
/// other logins' steps run in the same daemon (CT §13, CP §13). A class's
/// new size takes effect for steps that start after it.
#[derive(Default)]
struct Permits {
    classes: HashMap<PermitClass, (u32, Arc<Semaphore>)>,
}

/// Which of a transport's semaphores a step takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum PermitClass {
    /// A size from settings, which every login shares.
    Configured,
    /// The default for logins that draw on a plan's usage limits: a
    /// Claude subscription or setup token, a ChatGPT login.
    Plan,
    /// The default for every other login.
    Other,
}

impl PermitClass {
    /// The class and size of a transport's step: `configured` when it is
    /// not 0, else `default` in the plan or the other class.
    pub(crate) fn of(configured: u32, plan: bool, default: u32) -> (Self, u32) {
        match configured {
            0 if plan => (Self::Plan, default),
            0 => (Self::Other, default),
            size => (Self::Configured, size),
        }
    }
}

/// One chat's in-memory estimate and seal state.
struct ChatEntry {
    state: Arc<ExternalChatState>,
    /// An ephemeral chat's handle: the entry goes once the chat closes.
    owner: Option<Weak<EphemeralChat>>,
}

impl ChatEntry {
    fn closed(&self) -> bool {
        self.owner
            .as_ref()
            .is_some_and(|owner| owner.strong_count() == 0)
    }
}

/// The daemon's external providers. Expired resolutions, which hold
/// credential values, are dropped at each lookup and by the daemon's
/// periodic reap; a chat's state goes when the chat is deleted or, for an
/// ephemeral chat, closed. Endpoint memories last the daemon's lifetime by
/// design (EP §5.6.1): one per endpoint, holding no credential. A
/// credential command's value goes with the reap once no resolution holds
/// the command and the value is stale.
#[derive(Default)]
pub(crate) struct ExternalProviders {
    commands: CredentialCache,
    cache: Mutex<HashMap<ChatEnvironmentKey, Cached<ClaudeResolution>>>,
    codex_cache: Mutex<HashMap<ChatEnvironmentKey, Cached<codex::CodexResolution>>>,
    memories: Mutex<HashMap<String, Arc<EndpointMemory>>>,
    responses_memories: Mutex<HashMap<String, Arc<ResponsesMemory>>>,
    chats: Mutex<HashMap<SessionId, ChatEntry>>,
    permits: Mutex<Permits>,
    codex_permits: Mutex<Permits>,
    codex_statics: codex::CodexStatics,
    profile_checks: profile::ProfileChecks,
    /// What each chat environment's last `/login` Recheck heard from
    /// `claude auth status --json` and `codex login status`, as labels: a
    /// chat's resolution narrows `claude.no_usable_credential` and
    /// `codex.needs_codex_login` with it, as `quip provider check` narrows
    /// them, until the next Recheck (EP §6.5).
    logins: Mutex<HashMap<ChatEnvironmentKey, Logins>>,
    /// How many `/login` Rechecks run now.
    checks: Arc<AtomicUsize>,
    /// The one-time notices of the Codex pipe and the Claude-session
    /// transport (CP §3.4, CT §3.3).
    notices: Arc<notices::Offers>,
    /// The Codex pipe to each `CODEX_HOME`'s daemon (CP).
    pipes: codex_pipe::Pipes,
    /// The Claude-session transport's host, gate, permits and usage (CT).
    sessions: claude_session::Sessions,
    /// The custom Claude endpoints that refuse Quip's direct requests.
    gateway: Arc<gateway::GatewayRoutes>,
    /// A test's stand-in for the claude-session step a refused request
    /// takes, which the fake `claude` of `fixtures/fake-cli` can't run.
    #[cfg(test)]
    pub(crate) refusal_step: Mutex<Option<ModelProvider>>,
}

/// One chat environment's answers from the explicit login cross-checks.
#[derive(Clone, Default)]
struct Logins {
    claude: Option<AuthStatus>,
    codex: Option<CodexLoginState>,
}

/// What a Recheck heard from the provider's CLI about its login: `None`
/// when it heard nothing, so an older answer goes.
pub(crate) enum LoginAnswer {
    Claude(Option<AuthStatus>),
    Codex(Option<CodexLoginState>),
}

/// The most chat environments whose login answers are kept; past it they
/// start over.
const MAX_LOGINS: usize = 64;

/// How many `/login` Rechecks may run at once, daemon-wide: each spawns the
/// provider's CLI and may run a credential command.
pub(crate) const MAX_CHECKS: usize = 2;

/// One running Recheck's place among [`MAX_CHECKS`].
pub(crate) struct CheckPermit(Arc<AtomicUsize>);

impl Drop for CheckPermit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl ExternalProviders {
    /// The providers of a daemon whose state is under `state`, where the
    /// Codex pipe keeps its leases, catalogs and calibration records, the
    /// one-time notices their shown-state, and the claude-session transport
    /// its step directories.
    pub(crate) fn with_state(state: &std::path::Path) -> Self {
        let notices = Arc::new(notices::Offers::new(state));
        Self {
            pipes: codex_pipe::Pipes::new(state, env!("CARGO_PKG_VERSION"), Arc::clone(&notices)),
            sessions: claude_session::Sessions::new(state, Arc::clone(&notices)),
            notices,
            gateway: Arc::new(gateway::GatewayRoutes::new(state)),
            ..Self::default()
        }
    }

    /// Kills the `claude -p` steps an ended Quip daemon left running and
    /// removes their step directories (CT §14.2), in the background, when
    /// there are any. A live daemon's steps, its lock held, are never
    /// touched, whatever the settings say: leftovers are cleaned up even
    /// with the transport switched off. Returns the sweep it started.
    pub(crate) fn sweep_claude_sessions_at_start(
        &self,
    ) -> Option<tokio::task::JoinHandle<session_wire::SweepReport>> {
        let root = self.sessions.root()?.to_owned();
        if !session_wire::has_leftovers(&root) {
            return None;
        }
        let runtime = tokio::runtime::Handle::try_current().ok()?;
        Some(runtime.spawn_blocking(move || session_wire::sweep(&root)))
    }

    /// The chat's Claude resolution, from the cache while it is fresh and
    /// was made under the same settings generation. With the provider off
    /// it lists nothing, but still holds the configuration's credentials
    /// for the redactor.
    pub(crate) fn claude(
        &self,
        environment: &ChatEnvironment,
        settings: &ProvidersSettings,
        generation: u64,
    ) -> Arc<ClaudeResolution> {
        self.claude_within(
            environment,
            settings,
            generation,
            Some(profile::RESOLVE_WAIT),
        )
    }

    /// Before a request for one of the chat's Claude models: a resolution
    /// made without Claude Code's answer about its login waits for it.
    pub(crate) fn prepare_claude(
        &self,
        environment: &ChatEnvironment,
        settings: &ProvidersSettings,
        generation: u64,
    ) {
        if self.claude(environment, settings, generation).pending {
            self.claude_within(environment, settings, generation, None);
        }
    }

    /// [`Self::claude`], waiting at most `wait` for `claude auth status`;
    /// `None` waits for it.
    fn claude_within(
        &self,
        environment: &ChatEnvironment,
        settings: &ProvidersSettings,
        generation: u64,
        mut wait: Option<std::time::Duration>,
    ) -> Arc<ClaudeResolution> {
        let settings = &settings.claude;
        {
            let mut cache = lock(&self.cache);
            retain_fresh(&mut cache);
            if let Some(cached) = cache.get(&environment.key)
                && cached.generation == generation
                && cached.resolution.settings == *settings
                && cached.resolution.epoch == self.sessions.epoch()
                && cached.resolution.routes == self.gateway.stamp()
            {
                if !cached.resolution.pending {
                    return Arc::clone(&cached.resolution);
                }
                // The run is under way: look again without waiting.
                wait = wait.map(|_| std::time::Duration::ZERO);
            }
        }
        let epoch = self.sessions.epoch();
        let routes = self.gateway.stamp();
        let mut resolution = self.resolve(environment, settings, wait);
        resolution.epoch = epoch;
        resolution.routes = routes;
        let resolution = Arc::new(resolution);
        let mut cache = lock(&self.cache);
        retain_fresh(&mut cache);
        cache.insert(
            environment.key.clone(),
            Cached {
                generation,
                at: Instant::now(),
                resolution: Arc::clone(&resolution),
            },
        );
        resolution
    }

    /// Loads Claude Code's configuration for the chat, even with the
    /// provider off: loading only reads its settings files and runs nothing,
    /// and every chat's redactor needs the credentials they hold (EP §10.3).
    fn resolve(
        &self,
        environment: &ChatEnvironment,
        settings: &ClaudeProviderSettings,
        wait: Option<std::time::Duration>,
    ) -> ClaudeResolution {
        let view = environment.view();
        let Ok(dir) = claude_config::config_dir(&view) else {
            return ClaudeResolution::new(
                not_configured(
                    settings,
                    "claude.no_home",
                    "Quip found no HOME or CLAUDE_CONFIG_DIR in the chat's environment.",
                ),
                Credentials::default(),
                settings,
            );
        };
        let config = Arc::new(ClaudeConfig::load(
            &RealFs,
            &dir.path,
            Platform::current(),
            &view,
        ));
        let mut credentials = config.redaction_credentials(&view);
        let state = if settings.enabled == ProviderEnabled::Off {
            claude_off()
        } else {
            let login = lock(&self.logins)
                .get(&environment.key)
                .and_then(|logins| logins.claude.clone());
            self.endpoint(
                &config,
                &view,
                &dir.path,
                settings,
                login.as_ref(),
                &mut credentials,
                wait,
            )
        };
        let pending = state.is_checking();
        let mut resolution = ClaudeResolution::new(state, credentials, settings);
        resolution.pending = pending;
        resolution
    }

    /// The usable endpoint and models, or why there are none. The values a
    /// usable endpoint sends join `credentials`. A profile on disk is
    /// settled with Claude Code's answer first ([`profile`]); `login`, the
    /// chat's last Recheck answer, narrows a reason that no credential was
    /// found.
    #[allow(clippy::too_many_arguments)]
    fn endpoint(
        &self,
        config: &Arc<ClaudeConfig>,
        view: &EnvView,
        config_dir: &std::path::Path,
        settings: &ClaudeProviderSettings,
        login: Option<&AuthStatus>,
        credentials: &mut Credentials,
        wait: Option<std::time::Duration>,
    ) -> ClaudeState {
        let mut resolved = credentials::resolve(config, view, &RealFs);
        let label = quip_external_config::label(config_dir, view);
        // A step refused for its login asks Claude Code again (CT §3.1), and
        // a gateway route learned under the config dir is tried afresh.
        if self.sessions.take_signed_out(config_dir) {
            self.profile_checks.forget(config_dir);
            self.gateway.forget_config(label.as_str());
        }
        let spawner: profile::SharedSpawner = Arc::new(
            quip_external_config::ProcessSpawner::new(std::env::temp_dir())
                .allow_explicit_queries(),
        );
        let ask = || {
            self.profile_checks
                .ask_within(Arc::clone(&spawner), config, view, config_dir, wait)
        };
        if resolved.profile_pending() {
            let Some(outcome) = ask() else {
                return checking_login(settings);
            };
            resolved = resolved.settle_profile(&outcome, label.as_str());
        }
        // The transport rule (CT §3.1): `no_usable_credential` is refined
        // with Claude Code's own answer on the route path, unless the
        // transport couldn't serve it; a failed check keeps the verdict.
        let policy = claude_session::policy(settings);
        let user_settings = resolved.session_user_settings();
        let mut kind = gateway::login_kind(&resolved, &policy);
        let mut choice = claude_transport::choose(kind, &policy, user_settings);
        if choice == TransportChoice::Refine {
            choice = TransportChoice::Guidance { hint: None };
            let Some(outcome) = ask() else {
                return checking_login(settings);
            };
            if let Ok(status) = outcome {
                kind = LoginKind::refined(status.login());
                resolved = resolved.refine(&status, label.as_str());
                choice = claude_transport::choose(kind, &policy, user_settings);
            }
        }
        let direct_billing = |endpoint: &credentials::ClaudeEndpoint| match endpoint.billing {
            ClaudeBilling::Metered => Billing::Metered,
            ClaudeBilling::Unknown => Billing::Unknown,
        };
        let hint = match choice {
            TransportChoice::Session(plan) => {
                let direct = match &resolved.verdict {
                    Verdict::Ready(endpoint) => direct_billing(endpoint),
                    _ => Billing::Unknown,
                };
                let mut state = self.session_endpoint(
                    config,
                    view,
                    config_dir,
                    label.as_str(),
                    settings,
                    kind,
                    plan,
                    direct,
                    claude_session::model_endpoint(kind, &resolved.verdict),
                    wait,
                );
                if kind == LoginKind::Gateway
                    && let ClaudeState::Ready(ready) = &mut state
                    && let Verdict::Ready(endpoint) = &resolved.verdict
                {
                    ready.credentials = credential_slots(endpoint);
                }
                return state;
            }
            TransportChoice::Guidance { .. } if kind == LoginKind::Gateway => {
                return ClaudeState::Unavailable {
                    code: CLAUDE_SESSION_OFF.code,
                    text: CLAUDE_SESSION_OFF.text.into(),
                };
            }
            TransportChoice::Guidance { hint } => hint,
            TransportChoice::Direct | TransportChoice::Refine => None,
        };
        // The resolver's guidance, then the hint's sentence (CT §3.2).
        let hinted = |text: String| match hint {
            Some(hint) => format!("{text} {}", hint.guidance().text),
            None => text,
        };
        let mut endpoint = match resolved.verdict {
            Verdict::Ready(endpoint) => endpoint,
            Verdict::NotConfigured(reason) => {
                // A Recheck's answer narrows the reason, with the rule's hint
                // for the kind it names, as the Recheck's own lines give it
                // (CT §3.2).
                let narrowed = login
                    .filter(|_| reason.code == CLAUDE_NO_USABLE_CREDENTIAL.code)
                    .and_then(|status| {
                        let (verdict, reason) =
                            report::narrowed(&reason.text, status, label.as_str())?;
                        let kind = LoginKind::refined(status.login());
                        let text = match claude_transport::choose(kind, &policy, user_settings) {
                            TransportChoice::Guidance { hint: Some(hint) } => {
                                format!("{} {}", reason.text, hint.guidance().text)
                            }
                            _ => reason.text,
                        };
                        Some((verdict, reason.code, text))
                    });
                return match narrowed {
                    None => not_configured(settings, reason.code, &hinted(reason.text)),
                    Some((report::ClaudeVerdict::NotConfigured, code, text)) => {
                        not_configured(settings, code, &text)
                    }
                    Some((_, code, text)) => ClaudeState::Unavailable { code, text },
                };
            }
            Verdict::Unsupported(reason) | Verdict::Refused(reason) => {
                return ClaudeState::Unavailable {
                    code: reason.code,
                    text: hinted(reason.text),
                };
            }
        };
        let billing = direct_billing(&endpoint);
        let host = endpoint.base_url.host.clone();
        let first_party = endpoint.base_url.is_first_party();
        let slots = credential_slots(&endpoint);
        let models: Vec<ClaudeModel> =
            models::fallback_listing(&config.env, &config.settings, &settings.models)
                .into_iter()
                .map(|model| claude_model(config, model, settings, billing, &host))
                .collect();
        let Some(first) = models.first() else {
            return ClaudeState::Unavailable {
                code: "claude.no_models",
                text: "Claude Code's availableModels allows no model Quip can list.".into(),
            };
        };
        let base =
            AnthropicSettings::new(first.external().wire_model.clone(), first.traits.clone());
        endpoint.auth.share(&self.commands);
        let commands = endpoint.auth.commands().into_iter().cloned().collect();
        let credentials::ClaudeEndpoint {
            base_url,
            auth,
            headers,
            betas,
            transport,
            ..
        } = *endpoint;
        let plan = HttpPlan::claude(base_url, auth, headers, transport)
            .with_wait_notice(command_wait_notice());
        let provider = match AnthropicProvider::from_plan(plan, betas, base) {
            Ok(provider) => provider,
            Err(error) => {
                return ClaudeState::Unavailable {
                    code: "claude.client",
                    text: format!(
                        "Quip could not prepare the Claude client ({:?}).",
                        error.kind
                    ),
                };
            }
        };
        // Values leave their `Secret`s only in quip-models' HTTP layer, into
        // a set that gives none back.
        credentials.extend(&provider.redaction_credentials());
        let memory = Arc::clone(
            lock(&self.memories)
                .entry(provider.endpoint_key().as_str().to_owned())
                .or_default(),
        );
        let fallback = if first_party {
            None
        } else {
            let key = gateway::RouteKey {
                endpoint: provider.endpoint_key().as_str().to_owned(),
                credential: gateway::RouteKey::credential_of(&slots),
                config: label.as_str().to_owned(),
            };
            match self.gateway_fallback(
                config,
                view,
                config_dir,
                label.as_str(),
                settings,
                &policy,
                user_settings,
                billing,
                key,
                wait,
            ) {
                Ok(fallback) => fallback,
                Err(checking) => return checking,
            }
        };
        ClaudeState::Ready(Box::new(ReadyClaude {
            transport: ClaudeTransport::Direct(provider.with_memory(memory)),
            commands,
            aliases: claude_aliases(config, &models),
            models,
            credentials: slots,
            host,
            fallback,
        }))
    }

    /// The gateway fallback for a custom endpoint's chats, when the
    /// claude-session transport could serve the configuration as
    /// `transport = "claude-session"` would: not with the transport off,
    /// with `transport = "direct"` or without `claude` on `PATH`. Nothing
    /// runs unless a route is remembered, whose session route is built at
    /// once, waiting at most `wait` for `claude --version` (`Err` with the
    /// short state while it runs). A remembered route keeps its session
    /// refusal visible even when the CLI was removed or its gate blocks it.
    #[allow(clippy::too_many_arguments)]
    fn gateway_fallback(
        &self,
        config: &Arc<ClaudeConfig>,
        view: &EnvView,
        config_dir: &std::path::Path,
        label: &str,
        settings: &ClaudeProviderSettings,
        policy: &claude_transport::TransportPolicy,
        user_settings: Option<&'static str>,
        billing: Billing,
        key: gateway::RouteKey,
        wait: Option<Duration>,
    ) -> std::result::Result<Option<Box<GatewayFallback>>, ClaudeState> {
        let TransportChoice::Session(plan) =
            claude_transport::choose(LoginKind::Gateway, policy, user_settings)
        else {
            if policy.transport == claude_transport::TransportSetting::Auto
                && self.gateway.remembered(&key).is_some()
            {
                return Err(ClaudeState::Unavailable {
                    code: CLAUDE_SESSION_OFF.code,
                    text: CLAUDE_SESSION_OFF.text.into(),
                });
            }
            return Ok(None);
        };
        let remembered = self.gateway.remembered(&key);
        if remembered.is_none()
            && (self.sessions.root().is_none() || session_wire::find_claude(view).is_none())
        {
            return Ok(None);
        }
        let mut fallback = GatewayFallback {
            config: Arc::clone(config),
            view: view.clone(),
            config_dir: config_dir.to_owned(),
            config_label: label.to_owned(),
            plan,
            billing,
            remembered: None,
            key,
        };
        if let Some(remembered) = remembered {
            match self.fallback_state(&fallback, settings, wait) {
                ClaudeState::Ready(ready) => {
                    if let ClaudeTransport::Session(route) = ready.transport {
                        fallback.remembered = Some((remembered, route));
                    }
                }
                state => return Err(state),
            }
        }
        Ok(Some(Box::new(fallback)))
    }

    /// The claude-session state for `fallback`'s configuration
    /// ([`Self::session_endpoint`]).
    fn fallback_state(
        &self,
        fallback: &GatewayFallback,
        settings: &ClaudeProviderSettings,
        wait: Option<Duration>,
    ) -> ClaudeState {
        self.session_endpoint(
            &fallback.config,
            &fallback.view,
            &fallback.config_dir,
            &fallback.config_label,
            settings,
            LoginKind::Gateway,
            fallback.plan,
            fallback.billing,
            claude_session::SESSION_LABEL,
            wait,
        )
    }

    /// The session route for `fallback`, when the transport can serve it
    /// now; built when the endpoint refused a request.
    fn fallback_route(
        &self,
        fallback: &GatewayFallback,
        settings: &ClaudeProviderSettings,
    ) -> Option<claude_session::SessionRoute> {
        match self.fallback_state(fallback, settings, None) {
            ClaudeState::Ready(ready) => match ready.transport {
                ClaudeTransport::Session(route) => Some(route),
                ClaudeTransport::Direct(_) => None,
            },
            _ => None,
        }
    }

    /// The chat's in-memory estimate and seal state.
    pub(crate) fn chat_state(
        &self,
        environment: &ChatEnvironment,
        session: SessionId,
    ) -> Arc<ExternalChatState> {
        let mut chats = lock(&self.chats);
        chats.retain(|_, entry| !entry.closed());
        let entry = chats.entry(session).or_insert_with(|| ChatEntry {
            state: Arc::default(),
            owner: environment.owner.clone(),
        });
        Arc::clone(&entry.state)
    }

    /// Drops what deleted chats left: their estimate and seal state, and the
    /// resolutions cached for an ephemeral chat's snapshot.
    pub(crate) fn forget(&self, sessions: &[SessionId]) {
        lock(&self.chats).retain(|session, _| !sessions.contains(session));
        let kept = |key: &ChatEnvironmentKey| match key.snapshot {
            SnapshotKey::Ephemeral(session, _) => !sessions.contains(&session),
            SnapshotKey::Stored(_) => true,
        };
        lock(&self.cache).retain(|key, _| kept(key));
        lock(&self.codex_cache).retain(|key, _| kept(key));
        lock(&self.logins).retain(|key, _| kept(key));
    }

    /// A place for one more Recheck, or `None` while [`MAX_CHECKS`] run.
    pub(crate) fn check_permit(&self) -> Option<CheckPermit> {
        let mut running = self.checks.load(Ordering::Acquire);
        loop {
            if running >= MAX_CHECKS {
                return None;
            }
            match self.checks.compare_exchange_weak(
                running,
                running + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(CheckPermit(Arc::clone(&self.checks))),
                Err(now) => running = now,
            }
        }
    }

    /// Drops what the daemon keeps for a chat's environment: its cached
    /// resolutions, and every Claude Code login answer, so the chat's next
    /// request resolves again and asks Claude Code anew (EP §6.5's Recheck).
    pub(crate) fn forget_environment(&self, environment: &ChatEnvironment) {
        lock(&self.cache).remove(&environment.key);
        lock(&self.codex_cache).remove(&environment.key);
        self.profile_checks.clear();
    }

    /// Keeps what a Recheck heard about the provider's login for the chat's
    /// environment, in place of the last answer, and drops the chat's
    /// cached resolutions so its next request narrows its reason with it.
    pub(crate) fn record_login(&self, environment: &ChatEnvironment, answer: LoginAnswer) {
        let mut logins = lock(&self.logins);
        if logins.len() >= MAX_LOGINS && !logins.contains_key(&environment.key) {
            logins.clear();
        }
        let entry = logins.entry(environment.key.clone()).or_default();
        match answer {
            LoginAnswer::Claude(status) => entry.claude = status,
            LoginAnswer::Codex(state) => entry.codex = state,
        }
        drop(logins);
        // The check already reset the exact gateway key, if applicable.
        lock(&self.cache).remove(&environment.key);
        lock(&self.codex_cache).remove(&environment.key);
    }

    /// Whether the periodic reap has anything to drop later.
    pub(crate) fn has_expiring(&self) -> bool {
        !self.commands.is_empty()
            || !lock(&self.cache).is_empty()
            || !lock(&self.codex_cache).is_empty()
            || lock(&self.chats)
                .values()
                .any(|entry| entry.owner.is_some())
    }

    /// Drops expired resolutions, the state of closed ephemeral chats and
    /// the stale values of credential commands no resolution holds.
    pub(crate) fn prune(&self) {
        retain_fresh(&mut lock(&self.cache));
        retain_fresh(&mut lock(&self.codex_cache));
        lock(&self.chats).retain(|_, entry| !entry.closed());
        self.commands.prune();
    }

    /// Claude's concurrency permit, separate from Codex's and from local
    /// admission.
    fn permit(&self, size: u32) -> Arc<Semaphore> {
        permit(&self.permits, (PermitClass::Configured, size))
    }

    /// A chat's route to one of its Claude models, with the settings its
    /// resolution was made under.
    pub(crate) fn route(
        self: &Arc<Self>,
        environment: &ChatEnvironment,
        session: SessionId,
        resolution: &Arc<ClaudeResolution>,
        model: &ClaudeModel,
        preferences: &ChatModelPreferences,
        overrides: ContextOverrides,
    ) -> Routing {
        let ClaudeState::Ready(ready) = &resolution.state else {
            return Routing::Blocked(
                resolution
                    .unavailable(&model.row.id)
                    .unwrap_or_else(|| "provider_unavailable: claude".into()),
            );
        };
        let ceiling = model.ceiling(preferences);
        // The `[context]` settings of the turn apply here too: they can make
        // compaction earlier than the CLI's own threshold, never later.
        let Some(policy) = model
            .policy(ceiling)
            .map(|policy| policy.with_overrides(overrides))
        else {
            return Routing::Blocked(format!(
                "the {ceiling}-token context ceiling cannot hold a Claude request"
            ));
        };
        let settings = &resolution.settings;
        let state = self.chat_state(environment, session);
        let external = model.external();
        let session_route = |route: &claude_session::SessionRoute, notice: Option<String>| {
            let (provider, permit, mut notices) =
                match self.session_step(session, resolution, route, model, preferences, &state) {
                    Ok(step) => step,
                    Err(reason) => return Routing::Blocked(reason),
                };
            notices.extend(notice);
            Routing::Ready(Box::new(InferenceRoute {
                provider,
                estimator: Some(Arc::new(ExternalEstimator::new(
                    model.row.id.clone(),
                    TokenCounter::ClaudeEstimate,
                    Arc::clone(&state),
                ))),
                permit,
                gate: None,
                reasoning: None,
                context_tokens: None,
                context_limit: None,
                model: Some(model.row.id.clone()),
                policy: Some(policy),
                full_context: false,
                larger_policies: model
                    .larger_policies(ceiling)
                    .into_iter()
                    .map(|policy| policy.with_overrides(overrides))
                    .collect(),
                revoked: Cancellation::new(),
                assignment: Box::new(()),
                notices,
            }))
        };
        let (provider, fallback) = match &ready.transport {
            ClaudeTransport::Direct(provider) => match ready.fallback.as_deref() {
                // The gateway refused Quip's direct requests lately: the
                // session serves its chats, with the notice until a client
                // has it.
                Some(GatewayFallback {
                    remembered: Some((_, route)),
                    key,
                    ..
                }) => {
                    let notice = gateway_notice(&self.notices, &key.endpoint, &ready.host);
                    return session_route(route, notice);
                }
                fallback => (provider, fallback.is_some()),
            },
            ClaudeTransport::Session(route) => return session_route(route, None),
        };
        // The session route is built only if the endpoint refuses this
        // request ([`RefusedGateway`]).
        let refused = fallback.then(|| {
            Arc::new(RefusedGateway {
                providers: Arc::clone(self),
                resolution: Arc::clone(resolution),
                session,
                model: model.row.id.clone(),
                preferences: preferences.clone(),
                state: Arc::clone(&state),
            }) as Arc<dyn quip_models::wire::anthropic::RefusalFallback>
        });
        let anthropic = AnthropicSettings {
            effort: model.effort(preferences),
            effort_knob: model.knobs.effort.as_ref().map(|(knob, _)| knob.clone()),
            display: match settings.thinking_display {
                ThinkingDisplaySetting::Summarized => ThinkingDisplay::Summarized,
                ThinkingDisplaySetting::Omitted => ThinkingDisplay::Omitted,
            },
            cache: model.knobs.prompt_caching.then(|| {
                model.knobs.cache_ttl.unwrap_or(match settings.cache_ttl {
                    CacheTtlSetting::FiveMinutes => CacheTtl::FiveMinutes,
                    CacheTtlSetting::OneHour => CacheTtl::OneHour,
                })
            }),
            max_output_tokens: model.knobs.max_output_tokens.map(|(tokens, _)| tokens),
            api_window: Some(model.api_window),
            id: Some(model.row.id.clone()),
            seals: Some(Arc::clone(state.seals())),
            ..AnthropicSettings::new(external.wire_model.clone(), model.traits.clone())
        };
        let provider = provider.with_settings(anthropic);
        let provider = match refused {
            Some(refused) => provider.with_fallback(refused),
            None => provider,
        };
        Routing::Ready(Box::new(InferenceRoute {
            provider: ModelProvider::from(provider),
            estimator: Some(Arc::new(ExternalEstimator::new(
                model.row.id.clone(),
                TokenCounter::ClaudeEstimate,
                state,
            ))),
            permit: self.permit(settings.max_concurrent_requests),
            gate: None,
            reasoning: None,
            context_tokens: None,
            context_limit: None,
            model: Some(model.row.id.clone()),
            policy: Some(policy),
            full_context: false,
            larger_policies: model
                .larger_policies(ceiling)
                .into_iter()
                .map(|policy| policy.with_overrides(overrides))
                .collect(),
            revoked: Cancellation::new(),
            assignment: Box::new(()),
            notices: Vec::new(),
        }))
    }
}

/// A provider's concurrency permit, sized by the current settings. A new
/// size takes effect for later routes; requests already admitted keep the
/// old semaphore.
fn permit(permits: &Mutex<Permits>, (class, size): (PermitClass, u32)) -> Arc<Semaphore> {
    let mut permits = lock(permits);
    match permits.classes.get(&class) {
        Some((held, semaphore)) if *held == size => Arc::clone(semaphore),
        _ => {
            let semaphore = Arc::new(Semaphore::new(size as usize));
            permits
                .classes
                .insert(class, (size, Arc::clone(&semaphore)));
            semaphore
        }
    }
}

/// Drops resolutions past [`RESOLUTION_TTL`], with the credential values
/// they hold.
fn retain_fresh<R>(cache: &mut HashMap<ChatEnvironmentKey, Cached<R>>) {
    cache.retain(|_, cached| cached.at.elapsed() < RESOLUTION_TTL);
}

/// What a request that waits long for a credential command writes to the
/// daemon's log: the command's label, never its value (EP §4.2.5).
pub(crate) fn command_wait_notice() -> WaitNotice {
    Arc::new(|label: &str| eprintln!("quip: waiting for {label} to print a credential"))
}

/// The headers an endpoint fills, as labels (EP §6.8).
pub(crate) fn credential_slots(endpoint: &credentials::ClaudeEndpoint) -> Vec<CredentialSlot> {
    [
        ("authorization", &endpoint.auth.bearer),
        ("x-api-key", &endpoint.auth.api_key),
    ]
    .into_iter()
    .filter_map(|(header, slot)| {
        let origin = slot.as_ref()?.origin;
        Some(CredentialSlot {
            header: header.into(),
            source: origin.variable.into(),
            layer: origin.layer_label().into(),
        })
    })
    .collect()
}

/// The code of a Claude provider that is off in settings.
const CLAUDE_OFF: &str = "claude.disabled";

/// The reason code of a resolution made while `claude auth status` was
/// still running ([`profile::RESOLVE_WAIT`]).
pub(crate) const CLAUDE_CHECKING_LOGIN: &str = quip_types::CHECKING_CODES[0];

/// The reason code of a resolution made while `claude --version` was
/// still running ([`profile::RESOLVE_WAIT`]).
pub(crate) const CLAUDE_CHECKING_CLI: &str = quip_types::CHECKING_CODES[1];

/// The kind of the transport line of a custom endpoint whose chats go
/// through the claude CLI session because it refuses Quip's direct
/// requests ([`gateway`]).
pub(crate) const GATEWAY_REFUSED: &str = "gateway_refused";

/// The short state a chat shows while Claude Code has yet to say which
/// login it uses: hidden under `auto`, which may find nothing configured,
/// and unavailable under `on`. Neither is a failure: the next look finds
/// the answer.
fn checking_login(settings: &ClaudeProviderSettings) -> ClaudeState {
    checking(
        settings.enabled,
        CLAUDE_CHECKING_LOGIN,
        "Quip is still asking Claude Code which login it uses; its models are listed once it \
         answers.",
    )
}

/// [`checking_login`] for `claude --version`.
fn checking_cli(enabled: ProviderEnabled) -> ClaudeState {
    checking(
        enabled,
        CLAUDE_CHECKING_CLI,
        "Quip is still asking `claude` for its version; its models are listed once it answers.",
    )
}

fn checking(enabled: ProviderEnabled, code: &'static str, text: &str) -> ClaudeState {
    let text = text.to_owned();
    if enabled == ProviderEnabled::Auto {
        ClaudeState::Disabled { code, text }
    } else {
        ClaudeState::Unavailable { code, text }
    }
}

/// Claude while `[providers.claude] enabled` is `off`.
fn claude_off() -> ClaudeState {
    ClaudeState::Disabled {
        code: CLAUDE_OFF,
        text: "Claude models are off in Quip's settings ([providers.claude] enabled = \"off\")."
            .into(),
    }
}

/// Nothing usable is configured: hidden under `auto` and `off`, unusable
/// under `on`.
fn not_configured(
    settings: &ClaudeProviderSettings,
    code: &'static str,
    text: &str,
) -> ClaudeState {
    match settings.enabled {
        ProviderEnabled::Off => claude_off(),
        ProviderEnabled::Auto => ClaudeState::Disabled {
            code,
            text: text.to_owned(),
        },
        ProviderEnabled::On => ClaudeState::Unavailable {
            code,
            text: text.to_owned(),
        },
    }
}

fn claude_model(
    config: &ClaudeConfig,
    model: ResolvedClaudeModel,
    settings: &ClaudeProviderSettings,
    billing: Billing,
    host: &str,
) -> ClaudeModel {
    let honor = settings.honor_claude_code_env;
    let traits = ModelTraits::from_table(&model);
    let limits = models::limits(&model);
    let knobs = knobs::knobs(&config.env, &model, honor);
    let choices = windows::context_choices(
        &model,
        &config.env,
        &config.settings,
        honor,
        settings.default_context,
        MINIMUM_CLAUDE_CONTEXT,
    );
    let largest = choices
        .choices
        .last()
        .copied()
        .unwrap_or(UNKNOWN_API_WINDOW);
    let api_window = match models::api_window(&model) {
        ApiWindow::Known(window) => window,
        ApiWindow::Unknown => largest.max(UNKNOWN_API_WINDOW),
    };
    let wire = model.id.clone();
    let label = if model.one_m && api_window == models::ONE_MILLION {
        format!("{wire}{}", models::ONE_M_SUFFIX)
    } else {
        wire.clone()
    };
    let name = display_name(&wire);
    let reason = context_reason(&name, &choices);
    let output = knobs::output_limit(&limits, &knobs);
    let efforts = limits
        .efforts
        .iter()
        .map(|effort| EffortOption {
            id: (*effort).to_owned(),
            label: (*effort).to_owned(),
            description: String::new(),
        })
        .collect();
    let row = ChatModel {
        id: format!("{CLAUDE_PREFIX}{label}"),
        name,
        provider: ExternalProviderId::Claude.label().into(),
        thinking_levels: Vec::new(),
        context_tokens: largest,
        output_tokens: u32::try_from(output).unwrap_or(u32::MAX),
        images: traits.images,
        display_id: Some(label),
        context: Some(ModelContext {
            choices: choices.choices.clone(),
            default: choices.default,
            reason,
        }),
        external: Some(ExternalModelInfo {
            provider_id: ExternalProviderId::Claude,
            wire_model: wire,
            api_window,
            efforts,
            default_effort: knobs::default_effort(&limits, &knobs).map(str::to_owned),
            image_tier: traits.images.then_some(traits.image_tier),
            billing,
            endpoint_label: host.to_owned(),
            via: None,
            untested: false,
        }),
        local: None,
    };
    ClaudeModel {
        row,
        traits,
        knobs,
        api_window,
    }
}

/// `Claude Opus 5.5` for `claude-opus-5-5`, ignoring a date suffix; any
/// other id as it is.
fn display_name(id: &str) -> String {
    let Some(rest) = id.strip_prefix("claude-") else {
        return id.to_owned();
    };
    let mut parts = rest.split('-');
    let Some(family) = parts
        .next()
        .filter(|family| !family.is_empty() && family.chars().all(|c| c.is_ascii_lowercase()))
    else {
        return id.to_owned();
    };
    let version: Vec<&str> = parts.filter(|part| part.len() < 8).collect();
    if version.is_empty()
        || !version
            .iter()
            .all(|part| part.chars().all(|c| c.is_ascii_digit()))
    {
        return id.to_owned();
    }
    let mut family_name = family.to_owned();
    family_name[..1].make_ascii_uppercase();
    format!("Claude {family_name} {}", version.join("."))
}

fn context_reason(name: &str, choices: &windows::ContextChoices) -> String {
    let largest = choices.choices.last().copied().unwrap_or_default();
    let mut reason = match choices.source {
        ContextDefaultSource::Window => format!("{name} has a {} context window.", short(largest)),
        ContextDefaultSource::SpendDefault => format!(
            "{name} supports {}. {} is Quip's default for it.",
            short(largest),
            short(choices.default)
        ),
        ContextDefaultSource::QuipSetting => {
            "[providers.claude] default_context sets the default.".into()
        }
        ContextDefaultSource::AutoCompactEnv(_) => {
            "CLAUDE_CODE_AUTO_COMPACT_WINDOW sets the default.".into()
        }
        ContextDefaultSource::AutoCompactSetting(_) => {
            "Claude Code's autoCompactWindow sets the default.".into()
        }
    };
    if choices.capped_by_disable_1m {
        reason.push_str(" CLAUDE_CODE_DISABLE_1M_CONTEXT caps it at 200K.");
    }
    reason
}

fn short(tokens: u64) -> String {
    if tokens >= 1_000_000 && tokens.is_multiple_of(1_000_000) {
        format!("{}M", tokens / 1_000_000)
    } else {
        format!("{}K", tokens / 1_000)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_external_config::RootedFs;

    /// Every listed model with Claude Code's settings empty and `env`.
    fn listed(env: &[(&str, &str)], settings: &ClaudeProviderSettings) -> Vec<ClaudeModel> {
        let root = tempfile::tempdir().unwrap();
        let fs = RootedFs::new(root.path()).unwrap();
        let view = EnvView::from_vars(env.iter().copied());
        let config = ClaudeConfig::load(
            &fs,
            std::path::Path::new("/home/.claude"),
            Platform::current(),
            &view,
        );
        models::fallback_listing(&config.env, &config.settings, &settings.models)
            .into_iter()
            .map(|model| claude_model(&config, model, settings, Billing::Unknown, "gateway.test"))
            .collect()
    }

    #[test]
    fn every_claude_row_pairs_its_limits_with_one_source_each() {
        let settings = ClaudeProviderSettings {
            models: vec!["claude-opus-4-6[1m]".into(), "claude-haiku-4-5".into()],
            ..ClaudeProviderSettings::default()
        };
        let rows = listed(&[("CLAUDE_CODE_MAX_OUTPUT_TOKENS", "64000")], &settings);
        assert!(rows.len() >= 4, "{}", rows.len());
        for model in &rows {
            let row = &model.row;
            let context = row.context.as_ref().unwrap();
            let external = row.external.as_ref().unwrap();
            assert!(row.id.starts_with(CLAUDE_PREFIX), "{}", row.id);
            assert_eq!(row.provider, "Claude");
            assert!(row.thinking_levels.is_empty());
            assert_eq!(
                Some(row.context_tokens),
                context.choices.last().copied(),
                "{}",
                row.id
            );
            assert!(context.choices.contains(&context.default), "{}", row.id);
            assert!(context.choices.is_sorted());
            assert!(row.context_tokens <= external.api_window, "{}", row.id);
            assert_eq!(
                u64::from(row.output_tokens),
                model.traits.max_output.min(64_000),
                "{}",
                row.id
            );
            assert_eq!(row.images, external.image_tier.is_some(), "{}", row.id);
            assert_eq!(external.endpoint_label, "gateway.test");
            assert_eq!(
                row.display_id.as_deref(),
                row.id.strip_prefix(CLAUDE_PREFIX)
            );
            if let Some(default) = &external.default_effort {
                assert!(external.offers_effort(default), "{}", row.id);
            }
        }
        let opus = rows
            .iter()
            .find(|model| model.row.id == "claude/claude-opus-5-5")
            .expect("the opus alias lists Opus 5.5");
        let context = opus.row.context.as_ref().unwrap();
        assert_eq!(context.choices, [200_000, 400_000, 1_000_000]);
        assert_eq!(context.default, 400_000);
        assert_eq!(opus.row.name, "Claude Opus 5.5");
        let one_m = rows
            .iter()
            .find(|model| model.row.id == "claude/claude-opus-4-6[1m]")
            .expect("a [1m] extra lists with its suffix");
        assert_eq!(one_m.external().wire_model, "claude-opus-4-6");
        assert_eq!(one_m.row.context_tokens, 1_000_000);
    }

    #[test]
    fn a_claude_target_fits_below_the_cli_threshold_with_claude_counts() {
        let rows = listed(&[], &ClaudeProviderSettings::default());
        let opus = rows
            .iter()
            .find(|model| model.row.id == "claude/claude-opus-5-5")
            .unwrap();
        assert_eq!(opus.policy(400_000).unwrap().trigger_tokens(), 367_000);
        let system = SystemState::new("You are Quip.", Vec::new(), Vec::new());
        let target = opus.target_capacity(400_000, &system).unwrap();
        assert_eq!(target.limit_tokens, 367_000);
        assert_eq!(target.first_turn_tokens, FIRST_TURN_TOKENS);
        assert_eq!(target.counter, TokenCounter::ClaudeEstimate);
        assert_eq!(
            target.image_tier,
            Some(quip_types::ImageTier::AnthropicHighRes)
        );
        assert_eq!(target.source, CapacitySource::ChatCeiling);
        assert_eq!(target.item_cap, None);
        assert_eq!(
            target.overhead_tokens,
            quip_agent::compaction::FixedContextCosts::from_system_counted(
                &system,
                TokenCounter::ClaudeEstimate
            )
            .total()
        );
    }

    #[test]
    fn a_claude_ceiling_never_leaves_less_than_quips_smallest_below_its_trigger() {
        let opus = |env: &[(&str, &str)], settings: &ClaudeProviderSettings| {
            listed(env, settings)
                .into_iter()
                .find(|model| model.row.id == "claude/claude-opus-5-5")
                .unwrap()
        };
        // A small Claude Code compaction window is raised to the floor,
        // which compacts at Quip's smallest ceiling.
        let small = opus(
            &[("CLAUDE_CODE_AUTO_COMPACT_WINDOW", "20000")],
            &ClaudeProviderSettings::default(),
        );
        let context = small.row.context.as_ref().unwrap();
        assert_eq!(MINIMUM_CLAUDE_CONTEXT, 49_384);
        assert_eq!(context.default, MINIMUM_CLAUDE_CONTEXT);
        assert_eq!(
            context.choices,
            [MINIMUM_CLAUDE_CONTEXT, 200_000, 400_000, 1_000_000]
        );
        assert_eq!(
            small.policy(context.default).unwrap().trigger_tokens(),
            quip_agent::compaction::MINIMUM_CONTEXT_CEILING
        );
        // A shortfall suggests among the larger choices.
        assert_eq!(
            small
                .larger_policies(200_000)
                .iter()
                .map(|policy| (policy.context_window, policy.trigger_tokens()))
                .collect::<Vec<_>>(),
            [(400_000, 367_000), (1_000_000, 967_000)]
        );
        // An unknown model's small window uses Quip's own trigger instead of
        // one 33,000 tokens below it.
        let settings = ClaudeProviderSettings {
            models: vec!["claude-custom".into()],
            ..ClaudeProviderSettings::default()
        };
        let custom = listed(&[("CLAUDE_CODE_MAX_CONTEXT_TOKENS", "32000")], &settings)
            .into_iter()
            .find(|model| model.row.id == "claude/claude-custom")
            .unwrap();
        assert_eq!(custom.row.context.as_ref().unwrap().choices, [32_000]);
        assert_eq!(
            custom.policy(32_000),
            CompactionPolicy::for_capacity(32_000, custom.traits.max_output).ok()
        );
    }

    fn snapshot(home: &std::path::Path, base: &str) -> Vec<(OsString, OsString)> {
        [
            ("HOME", home.to_str().unwrap()),
            ("ANTHROPIC_BASE_URL", base),
            ("ANTHROPIC_API_KEY", "quip-sentinel-snapshot-token-0001"),
        ]
        .into_iter()
        .map(|(name, value)| (OsString::from(name), OsString::from(value)))
        .collect()
    }

    fn endpoint(resolution: &ClaudeResolution) -> String {
        let ClaudeState::Ready(ready) = &resolution.state else {
            panic!("expected a usable Claude endpoint");
        };
        let ClaudeTransport::Direct(provider) = &ready.transport else {
            panic!("expected the direct path");
        };
        provider.endpoint_key().as_str().to_owned()
    }

    #[test]
    fn a_refreshed_snapshot_resolves_again_and_the_same_one_is_reused() {
        let home = tempfile::tempdir().unwrap();
        let providers = ExternalProviders::default();
        let mut settings = ProvidersSettings::default();
        settings.claude.enabled = ProviderEnabled::On;
        let cwd = PathBuf::from("/project");
        let first_id = EnvironmentId::new();
        let first = ChatEnvironment::stored(
            first_id,
            cwd.clone(),
            snapshot(home.path(), "http://127.0.0.1:1"),
        );
        let resolved = providers.claude(&first, &settings, 0);
        assert!(Arc::ptr_eq(
            &resolved,
            &providers.claude(&first, &settings, 0)
        ));
        assert_eq!(resolved.credentials().len(), 1);
        // A refreshed snapshot has a new id, which resolves with its own
        // variables at once.
        let refreshed = ChatEnvironment::stored(
            EnvironmentId::new(),
            cwd.clone(),
            snapshot(home.path(), "http://127.0.0.1:2"),
        );
        let again = providers.claude(&refreshed, &settings, 0);
        assert_ne!(endpoint(&resolved), endpoint(&again));
        // Another directory resolves on its own; a new settings generation
        // resolves again.
        let elsewhere = ChatEnvironment::stored(
            first_id,
            PathBuf::from("/elsewhere"),
            snapshot(home.path(), "http://127.0.0.1:1"),
        );
        assert!(!Arc::ptr_eq(
            &resolved,
            &providers.claude(&elsewhere, &settings, 0)
        ));
        assert!(!Arc::ptr_eq(
            &resolved,
            &providers.claude(&first, &settings, 1)
        ));
        // Off lists nothing, but its credentials still reach the redactor.
        settings.claude.enabled = ProviderEnabled::Off;
        let off = providers.claude(&first, &settings, 2);
        assert!(off.is_disabled() && off.models().is_empty());
        assert!(off.credentials().is_empty(), "the snapshot's own are named");
        std::fs::create_dir_all(home.path().join(".claude")).unwrap();
        std::fs::write(
            home.path().join(".claude/settings.json"),
            r#"{"env":{"CLAUDE_CODE_OAUTH_TOKEN":"quip-sentinel-settings-token-0002"}}"#,
        )
        .unwrap();
        let off = providers.claude(&first, &settings, 3);
        assert!(off.is_disabled());
        assert_eq!(
            off.credentials().names().collect::<Vec<_>>(),
            ["CLAUDE_CODE_OAUTH_TOKEN"]
        );
    }

    #[test]
    fn a_blocked_claude_chat_says_off_only_when_claude_is_off() {
        let home = tempfile::tempdir().unwrap();
        let providers = ExternalProviders::default();
        let chat = ChatEnvironment::stored(
            EnvironmentId::new(),
            PathBuf::from("/project"),
            vec![(OsString::from("HOME"), home.path().as_os_str().to_owned())],
        );
        let mut settings = ProvidersSettings::default();
        settings.claude.enabled = ProviderEnabled::Off;
        let off = providers.claude(&chat, &settings, 0);
        let reason = off.unavailable("claude/claude-opus-5-5").unwrap();
        assert!(
            reason.starts_with("provider_unavailable: claude.disabled. Claude models are off"),
            "{reason}"
        );
        // Under auto with nothing usable, the chat's turn names what is
        // missing, as /login and `quip provider show --session` do.
        settings.claude.enabled = ProviderEnabled::Auto;
        let auto = providers.claude(&chat, &settings, 1);
        assert!(auto.is_disabled());
        let status = auto.status();
        let reason = auto.unavailable("claude/claude-opus-5-5").unwrap();
        assert_eq!(
            reason,
            format!("provider_unavailable: {}. {}", status.code, status.guidance)
        );
        assert_eq!(status.code, "claude.no_usable_credential");
        assert!(!reason.contains("are off"), "{reason}");
        assert_eq!(auto.unavailable("codex/gpt-5.5"), None);
    }

    #[test]
    fn rechecks_are_bounded_and_forgetting_a_chat_drops_its_resolutions() {
        let providers = ExternalProviders::default();
        let permits: Vec<_> = (0..MAX_CHECKS)
            .map(|_| providers.check_permit().expect("a free place"))
            .collect();
        assert!(providers.check_permit().is_none(), "all places are taken");
        drop(permits);
        assert!(providers.check_permit().is_some(), "places come back");

        let home = tempfile::tempdir().unwrap();
        let mut settings = ProvidersSettings::default();
        settings.claude.enabled = ProviderEnabled::On;
        let chat = |url| {
            ChatEnvironment::stored(
                EnvironmentId::new(),
                PathBuf::from("/project"),
                snapshot(home.path(), url),
            )
        };
        let (rechecked, other) = (chat("http://127.0.0.1:1"), chat("http://127.0.0.1:2"));
        providers.claude(&rechecked, &settings, 0);
        providers.claude(&other, &settings, 0);
        assert_eq!(lock(&providers.cache).len(), 2);
        providers.forget_environment(&rechecked);
        let cache = lock(&providers.cache);
        assert_eq!(cache.len(), 1);
        assert!(cache.contains_key(&other.key), "other chats keep theirs");
    }

    #[test]
    fn a_reused_private_id_cannot_reuse_provider_credentials() {
        let home = tempfile::tempdir().unwrap();
        let providers = ExternalProviders::default();
        let mut settings = ProvidersSettings::default();
        settings.claude.enabled = ProviderEnabled::On;
        let id = SessionId::new();
        let resolve = |endpoint| {
            let chat = EphemeralChat::detached(id, snapshot(home.path(), endpoint));
            let env = ChatEnvironment::ephemeral(&chat, PathBuf::from("/project"));
            let result = providers.claude(&env, &settings, 0);
            assert!(Arc::ptr_eq(&result, &providers.claude(&env, &settings, 0)));
            (chat.lifetime, result)
        };
        let first = resolve("http://127.0.0.1:1");
        let second = resolve("http://127.0.0.1:2");
        assert_ne!(first.0, second.0);
        assert!(!Arc::ptr_eq(&first.1, &second.1));
        providers.forget(&[id]);
        assert!(lock(&providers.cache).is_empty());
    }

    #[test]
    fn deleted_and_closed_chats_and_expired_resolutions_leave_nothing_behind() {
        let home = tempfile::tempdir().unwrap();
        let providers = ExternalProviders::default();
        let mut settings = ProvidersSettings::default();
        settings.claude.enabled = ProviderEnabled::On;
        let stored = ChatEnvironment::stored(
            EnvironmentId::new(),
            PathBuf::from("/project"),
            snapshot(home.path(), "http://127.0.0.1:1"),
        );
        let durable = SessionId::new();
        providers.claude(&stored, &settings, 0);
        providers.chat_state(&stored, durable);
        assert!(providers.has_expiring(), "a cached resolution expires");

        // An ephemeral chat's state and resolution go once it closes.
        let chat = EphemeralChat::detached(
            SessionId::new(),
            snapshot(home.path(), "http://127.0.0.1:2"),
        );
        let ephemeral = ChatEnvironment::ephemeral(&chat, PathBuf::from("/project"));
        providers.claude(&ephemeral, &settings, 0);
        let state = providers.chat_state(&ephemeral, chat.id);
        assert!(Arc::ptr_eq(
            &state,
            &providers.chat_state(&ephemeral, chat.id)
        ));
        assert!(providers.has_expiring());
        assert_eq!(lock(&providers.cache).len(), 2);
        let id = chat.id;
        drop((chat, ephemeral, state));
        providers.prune();
        assert!(!lock(&providers.chats).contains_key(&id));
        assert!(lock(&providers.chats).contains_key(&durable));

        // Deleting a chat forgets its state and its ephemeral resolutions.
        providers.forget(&[durable, id]);
        assert!(lock(&providers.chats).is_empty());
        assert_eq!(lock(&providers.cache).len(), 1, "the stored snapshot's");

        // Expired resolutions, with their credentials, go at the next lookup
        // or reap.
        for cached in lock(&providers.cache).values_mut() {
            cached.at -= RESOLUTION_TTL;
        }
        assert!(providers.has_expiring());
        providers.prune();
        assert!(lock(&providers.cache).is_empty());
        assert!(!providers.has_expiring());
    }

    #[test]
    fn claude_ids_get_readable_names() {
        assert_eq!(display_name("claude-opus-5-5"), "Claude Opus 5.5");
        assert_eq!(
            display_name("claude-haiku-4-5-20251001"),
            "Claude Haiku 4.5"
        );
        assert_eq!(display_name("claude-fable-5"), "Claude Fable 5");
        assert_eq!(
            display_name("us.anthropic.claude-sonnet-4-6-v1:0"),
            "us.anthropic.claude-sonnet-4-6-v1:0"
        );
        assert_eq!(display_name("claude-custom"), "claude-custom");
    }

    /// Daemon start removes the step directories an ended daemon left under
    /// `$QUIP_STATE/claude-session`, settings or not, and never a live
    /// daemon's; with nothing left over it starts no sweep.
    #[tokio::test]
    async fn the_start_sweep_removes_only_an_ended_daemons_claude_steps() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        let providers = ExternalProviders::with_state(&state);
        assert!(providers.sweep_claude_sessions_at_start().is_none());
        assert!(
            ExternalProviders::default()
                .sweep_claude_sessions_at_start()
                .is_none()
        );

        // A live daemon's step, its instance locked, and an ended daemon's,
        // left without a lock.
        let session_root = state.join(session_wire::STATE_DIR);
        let (live, _) = session_wire::ClaudeSessionHost::open(&session_root).unwrap();
        let step = live.step().unwrap();
        assert!(providers.sweep_claude_sessions_at_start().is_none());
        let ended = session_root
            .join(session_wire::RUN_DIR)
            .join("0193a6f0-0000-7000-8000-000000000000");
        let left = ended.join(format!("{}left", session_wire::STEP_PREFIX));
        std::fs::create_dir_all(left.join(session_wire::SESSION_DIR)).unwrap();
        std::fs::write(left.join(session_wire::OVERLAY_FILE), "{}").unwrap();

        let sweep = providers.sweep_claude_sessions_at_start().expect("a sweep");
        let report = sweep.await.unwrap();
        assert_eq!(
            (report.instances, report.steps, report.killed, report.failed),
            (1, 1, 0, 0)
        );
        assert!(!ended.exists());
        assert!(step.path().is_dir());
        assert!(providers.sweep_claude_sessions_at_start().is_none());
    }
}
