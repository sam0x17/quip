//! The Claude-session transport's runtime side (CT §3, §11.3, §13,
//! milestone T3): which transport a chat's Claude resolution takes, the
//! step host and the gate the daemon shares, the transport's permits, its
//! one-time notices and the plan usage its steps report.
//!
//! The transport rule itself is `quip_external_config::claude::transport`.
//! A `claude.no_usable_credential` verdict is refined on the route path
//! with `claude auth status --json`, kept ten minutes per binary, config
//! dir and environment ([`super::profile`]) and asked again once a step was
//! refused for its login (CT §3.1). Every setting comes from Quip's user
//! settings, the only layer that holds `[providers]` (EP §4.2.3).

use super::notices::{NoticeKey, Offers};
use super::*;
use crate::settings::{ClaudeSessionAudit, ClaudeSettingSources};
use quip_external_config::{
    claude::transport::{self as rule, LoginKind, SessionPlan, SessionProfile, TransportPolicy},
    guidance,
};
use quip_models::{
    external::http::EndpointKey,
    wire::{
        claude_session::{
            self as wire, Audit, ClaudeSessionGate, ClaudeSessionHost, ClaudeSessionProvider,
            ClaudeSessionSettings, Profile, RateLimitInfo, StepObserver,
        },
        common::ProviderScrub,
    },
};
use quip_types::{PlanUsage, ProviderTransport};
use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::atomic::AtomicU64;

/// The one-time notice's version (CT §3.3): a new one shows again.
pub(crate) const NOTICE_VERSION: u32 = 1;

/// The notice store's scope for the transport's one-time notice.
const NOTICE_SCOPE: &str = "claude-session";

/// The notice store's scope for `claude.session_user_settings`.
const USER_SETTINGS_SCOPE: &str = "claude-session-user-settings";

/// The status's transport name.
pub(crate) const TRANSPORT: &str = "claude-session";

/// How the transport's models name their endpoint in `/model`.
pub(crate) const SESSION_LABEL: &str = "Claude session";

/// The most config dirs whose usage and sign-in state are kept; past it
/// they start over.
const MAX_DIRS: usize = 16;

/// Quip's transport settings, from its user settings only.
pub(crate) fn policy(settings: &ClaudeProviderSettings) -> TransportPolicy {
    TransportPolicy {
        transport: settings.transport,
        enabled: settings.session.enabled,
        setting_sources: settings.session.setting_sources,
        opt_in_smoke_recorded: rule::OPT_IN_SMOKE_RECORDED,
    }
}

/// The one-time notice for `kind`'s login under `config_label` (CT §3.3,
/// §16), or `None` for a kind that needs none.
pub(crate) fn first_use_notice(kind: LoginKind, config_label: &str) -> Option<String> {
    let usage = match kind {
        LoginKind::Subscription => guidance::CLAUDE_SESSION_USAGE_SUBSCRIPTION,
        LoginKind::SetupToken => guidance::CLAUDE_SESSION_USAGE_SETUP_TOKEN,
        _ => return None,
    };
    Some(guidance::CLAUDE_SESSION_NOTICE.render(&[
        ("login", kind.label()),
        ("config dir", config_label),
        ("usage", usage),
    ]))
}

/// The billing a session model shows: a plan's usage for the subscription
/// kinds, the key owner's metered usage for the API-key kinds.
pub(crate) fn billing(kind: LoginKind, direct: Billing) -> Billing {
    match kind {
        LoginKind::Subscription | LoginKind::SetupToken => Billing::Unknown,
        LoginKind::KeychainKey | LoginKind::HelperNotYet | LoginKind::ProfileNotYet => {
            Billing::Metered
        }
        _ => direct,
    }
}

/// The transport's route for one resolution: everything a step needs that
/// the chat's model and preferences don't give.
pub(crate) struct SessionRoute {
    pub(crate) kind: LoginKind,
    pub(crate) plan: SessionPlan,
    /// The `claude` binary's realpath.
    pub(crate) program: PathBuf,
    /// The Claude Code version `claude --version` reported, if it did.
    pub(crate) version: Option<String>,
    snapshot: Arc<EnvView>,
    /// The user's Claude Code config dir, which keys the notice, the usage
    /// and the sign-in state.
    config_dir: PathBuf,
    config_label: String,
    endpoint: EndpointKey,
    cleanup_period_days: Option<u64>,
    enabled_plugins: Vec<String>,
    usage: Arc<UsageMemory>,
}

impl SessionRoute {
    /// The status's transport line: the kind, the login and the plan's
    /// usage its steps last reported.
    pub(crate) fn status(&self) -> ProviderTransport {
        ProviderTransport {
            transport: TRANSPORT.into(),
            kind: self.kind.key().into(),
            login: self.kind.label().into(),
            plan_usage: self.usage.plan_usage(&self.config_dir),
        }
    }
}

/// What the daemon keeps for the transport.
#[derive(Default)]
pub(crate) struct Sessions {
    /// `$QUIP_STATE/claude-session`; without it no route is built.
    root: Option<PathBuf>,
    /// Where steps keep their scratch, when not the default.
    scratch: Option<PathBuf>,
    /// Opened at the first route.
    host: Mutex<Option<ClaudeSessionHost>>,
    gate: Option<ClaudeSessionGate>,
    notices: Arc<Offers>,
    permits: Mutex<Permits>,
    usage: Arc<UsageMemory>,
    signed_out: Arc<SignedOut>,
}

impl Sessions {
    pub(crate) fn new(state: &Path, notices: Arc<Offers>) -> Self {
        let root = state.join(wire::STATE_DIR);
        Self {
            gate: Some(ClaudeSessionGate::new(&root, env!("CARGO_PKG_VERSION"))),
            root: Some(root),
            notices,
            ..Self::default()
        }
    }

    /// `$QUIP_STATE/claude-session`, when this daemon has a state
    /// directory.
    pub(crate) fn root(&self) -> Option<&Path> {
        self.root.as_deref()
    }

    /// Steps keep their scratch under `scratch` instead of the default.
    #[cfg(test)]
    pub(crate) fn with_scratch(mut self, scratch: PathBuf) -> Self {
        self.scratch = Some(scratch);
        self
    }

    /// The step host, opened on first use; why there is none otherwise, as
    /// a route's blocked reason.
    fn host(&self) -> std::result::Result<ClaudeSessionHost, String> {
        let Some(root) = &self.root else {
            return Err(unavailable_state());
        };
        let mut host = lock(&self.host);
        if let Some(host) = host.as_ref() {
            return Ok(host.clone());
        }
        let opened = match &self.scratch {
            Some(scratch) => ClaudeSessionHost::open_with_scratch(root, scratch),
            None => ClaudeSessionHost::open(root),
        };
        match opened {
            Ok((opened, _)) => {
                *host = Some(opened.clone());
                Ok(opened)
            }
            Err(error) => Err(format!(
                "provider_unavailable: claude.session_state. Quip couldn't prepare the \
                 Claude-session transport's directories ({}).",
                error.kind()
            )),
        }
    }

    /// The transport's permit (CT §13): `max_concurrent`, or 2 for the
    /// subscription kinds and 4 otherwise when it is 0, each its own
    /// semaphore, so subscription steps share 2 whatever other logins run.
    /// It is separate from the direct path's and from local admission.
    pub(crate) fn permit(&self, max_concurrent: u32, kind: LoginKind) -> Arc<Semaphore> {
        permit(
            &self.permits,
            PermitClass::of(max_concurrent, kind.on_by_default(), kind.default_permits()),
        )
    }

    /// Bumped whenever a step is refused for its login, so cached
    /// resolutions resolve again.
    pub(crate) fn epoch(&self) -> u64 {
        self.signed_out.epoch.load(Ordering::Acquire)
    }

    /// Whether a step for `config_dir` was refused for its login since the
    /// last look: `claude auth status` runs again (CT §3.1).
    pub(crate) fn take_signed_out(&self, config_dir: &Path) -> bool {
        lock(&self.signed_out.dirs).remove(config_dir)
    }

    fn observer(&self, config_dir: &Path) -> Arc<dyn StepObserver> {
        Arc::new(Observer {
            config_dir: config_dir.to_owned(),
            usage: Arc::clone(&self.usage),
            signed_out: Arc::clone(&self.signed_out),
        })
    }

    /// The notices a route for `route` carries: the one-time notice and
    /// the user-settings notice, each until a client has it.
    fn notices(&self, route: &SessionRoute) -> Vec<String> {
        let mut notices = Vec::new();
        if route.plan.notice
            && let Some(text) = first_use_notice(route.kind, &route.config_label)
        {
            let key = NoticeKey {
                scope: NOTICE_SCOPE,
                home: &route.config_dir,
                kind: route.kind.key(),
                version: NOTICE_VERSION,
            };
            if self.notices.due(&key) {
                self.notices.offer(&text, &key);
                notices.push(text);
            }
        }
        if let Some(variable) = route.plan.user_settings {
            let key = NoticeKey {
                scope: USER_SETTINGS_SCOPE,
                home: &route.config_dir,
                kind: variable,
                version: NOTICE_VERSION,
            };
            if self.notices.due(&key) {
                let text = guidance::CLAUDE_SESSION_USER_SETTINGS.render(&[("variable", variable)]);
                self.notices.offer(&text, &key);
                notices.push(text);
            }
        }
        notices
    }
}

fn unavailable_state() -> String {
    "provider_unavailable: claude.session_state. This Quip daemon has no state directory for \
     the Claude-session transport."
        .into()
}

/// Which config dirs had a step refused for its login.
#[derive(Default)]
struct SignedOut {
    epoch: AtomicU64,
    dirs: Mutex<HashSet<PathBuf>>,
}

/// The plan usage each config dir's steps last reported, and the warnings
/// already shown (CT §11.3).
#[derive(Default)]
pub(crate) struct UsageMemory {
    dirs: Mutex<HashMap<PathBuf, DirUsage>>,
}

#[derive(Default)]
struct DirUsage {
    /// Each window's utilization, in percent.
    windows: BTreeMap<String, u32>,
    /// The windows warned about, with the reset each warning was for.
    warned: HashSet<(String, Option<u64>)>,
}

impl UsageMemory {
    /// Keeps `info`'s utilization; `true` when it is a warning not yet
    /// shown for its window and reset and `notify` says the step shows it,
    /// which marks it shown.
    fn record(&self, config_dir: &Path, info: &RateLimitInfo, notify: bool) -> bool {
        let mut dirs = lock(&self.dirs);
        if dirs.len() >= MAX_DIRS && !dirs.contains_key(config_dir) {
            dirs.clear();
        }
        let usage = dirs.entry(config_dir.to_owned()).or_default();
        let window = info.window.clone().unwrap_or_default();
        if let Some(percent) = info.utilization {
            usage.windows.insert(window.clone(), percent);
        }
        notify && info.warning() && usage.warned.insert((window, info.resets_at_ms))
    }

    /// The short window's and the most-used weekly window's utilization.
    fn plan_usage(&self, config_dir: &Path) -> Option<PlanUsage> {
        let dirs = lock(&self.dirs);
        let usage = dirs.get(config_dir)?;
        let percent = |value: u32| u8::try_from(value.min(100)).unwrap_or(100);
        let primary = usage.windows.get("five_hour").copied().map(percent);
        let secondary = usage
            .windows
            .iter()
            .filter(|(window, _)| window.starts_with("seven_day"))
            .map(|(_, used)| *used)
            .max()
            .map(percent);
        (primary.is_some() || secondary.is_some()).then_some(PlanUsage {
            primary_percent: primary,
            secondary_percent: secondary,
        })
    }
}

/// What a route's steps report to the daemon.
struct Observer {
    config_dir: PathBuf,
    usage: Arc<UsageMemory>,
    signed_out: Arc<SignedOut>,
}

impl StepObserver for Observer {
    fn rate_limit(&self, info: &RateLimitInfo, notify: bool) -> Option<String> {
        if !self.usage.record(&self.config_dir, info, notify) {
            return None;
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_millis() as u64);
        info.warning_text(now)
    }

    fn signed_out(&self) {
        let mut dirs = lock(&self.signed_out.dirs);
        if dirs.len() >= MAX_DIRS {
            dirs.clear();
        }
        dirs.insert(self.config_dir.clone());
        self.signed_out.epoch.fetch_add(1, Ordering::AcqRel);
    }
}

/// The date the chat started, `YYYY-MM-DD` in UTC, from its id (a UUIDv7
/// holds its creation time): the context lines keep it for the chat's life
/// (CT §4.3).
fn started(session: SessionId) -> Option<String> {
    let (seconds, _) = session.0.get_timestamp()?.to_unix();
    Some(wire::utc_date(seconds.saturating_mul(1_000)))
}

impl ExternalProviders {
    /// A usable session endpoint for `kind` under `plan`, or why there is
    /// none (CT §3.1, §3.4), a binary the gate blocks included (CT §12.3).
    /// Nothing runs but `claude --version`, once per binary.
    #[expect(clippy::too_many_arguments, reason = "one resolution's parts")]
    pub(super) fn session_endpoint(
        &self,
        config: &ClaudeConfig,
        view: &EnvView,
        config_dir: &Path,
        config_label: &str,
        settings: &ClaudeProviderSettings,
        kind: LoginKind,
        plan: SessionPlan,
        direct: Billing,
    ) -> ClaudeState {
        let Some(root) = self.sessions.root() else {
            return ClaudeState::Unavailable {
                code: "claude.session_state",
                text: "This Quip daemon has no state directory for the Claude-session transport."
                    .into(),
            };
        };
        let Some(program) = wire::find_claude(view) else {
            return ClaudeState::Unavailable {
                code: guidance::CLAUDE_CLI_MISSING.code,
                text: guidance::CLAUDE_CLI_MISSING.text.into(),
            };
        };
        let gateway = config
            .env
            .value("ANTHROPIC_BASE_URL")
            .and_then(credentials::BaseUrl::parse)
            .map(|url| url.host);
        let endpoint = match plan.profile {
            SessionProfile::UserConfig => {
                EndpointKey::claude_session(config_dir, "user-config", gateway.as_deref())
            }
            SessionProfile::Isolated => EndpointKey::claude_session(
                &root.join(wire::CONFIG_DIR),
                "isolated",
                gateway.as_deref(),
            ),
        };
        let spawner = quip_external_config::ProcessSpawner::new(std::env::temp_dir());
        let version = quip_external_config::spawn::claude_version(
            &codex::CachingSpawner::new(&spawner, &self.codex_statics),
            view,
        );
        // A binary whose every step the gate would refuse, too old or with
        // a failed calibration that its version doesn't replace (CT §12.3).
        if let Some((code, text)) = self
            .sessions
            .gate
            .as_ref()
            .and_then(|gate| gate.standing_block(&program, version.as_deref()))
        {
            return ClaudeState::Unavailable { code, text };
        }
        let billing = billing(kind, direct);
        let models: Vec<ClaudeModel> =
            models::fallback_listing(&config.env, &config.settings, &settings.models)
                .into_iter()
                .map(|model| claude_model(config, model, settings, billing, SESSION_LABEL))
                .collect();
        if models.is_empty() {
            return ClaudeState::Unavailable {
                code: "claude.no_models",
                text: "Claude Code's availableModels allows no model Quip can list.".into(),
            };
        }
        ClaudeState::Ready(Box::new(ReadyClaude {
            transport: ClaudeTransport::Session(SessionRoute {
                kind,
                plan,
                program,
                version,
                snapshot: Arc::new(view.clone()),
                config_dir: config_dir.to_owned(),
                config_label: config_label.to_owned(),
                endpoint,
                cleanup_period_days: config.settings.cleanup_period_days(),
                enabled_plugins: config.settings.enabled_plugins().to_vec(),
                usage: Arc::clone(&self.sessions.usage),
            }),
            commands: Vec::new(),
            models,
            credentials: Vec::new(),
            host: SESSION_LABEL.into(),
            fallback: None,
        }))
    }

    /// The provider, permit and notices of a chat's step on `route`, or why
    /// it is blocked.
    pub(super) fn session_step(
        &self,
        session: SessionId,
        resolution: &ClaudeResolution,
        route: &SessionRoute,
        model: &ClaudeModel,
        preferences: &ChatModelPreferences,
        state: &ExternalChatState,
    ) -> std::result::Result<(ModelProvider, Arc<Semaphore>, Vec<String>), String> {
        let host = self.sessions.host()?;
        let gate = self.sessions.gate.clone().ok_or_else(unavailable_state)?;
        let settings = &resolution.settings;
        let external = model.external();
        let ceiling = model.ceiling(preferences);
        let credentials = resolution.credentials();
        let known = quip_agent::secrets::KnownSecrets::with_credentials(
            std::iter::empty::<(&str, &str)>(),
            &credentials,
        );
        let step = ClaudeSessionSettings {
            effort: model.effort(preferences),
            effort_knob: model.knobs.effort.as_ref().map(|(knob, _)| knob.clone()),
            display: match settings.thinking_display {
                ThinkingDisplaySetting::Summarized => ThinkingDisplay::Summarized,
                ThinkingDisplaySetting::Omitted => ThinkingDisplay::Omitted,
            },
            max_output_tokens: model.knobs.max_output_tokens.map(|(tokens, _)| tokens),
            api_window: Some(model.api_window),
            profile: match route.plan.profile {
                SessionProfile::UserConfig => Profile::UserConfig,
                SessionProfile::Isolated => Profile::Isolated {
                    config_dir: host.isolated_config_dir().to_owned(),
                },
            },
            setting_sources: route.plan.setting_sources,
            audit: match settings.session.audit {
                ClaudeSessionAudit::Records => Audit::Records,
                ClaudeSessionAudit::DebugLog => Audit::DebugLog,
            },
            cleanup_period_days: route.cleanup_period_days,
            enabled_plugins: if route.plan.setting_sources == ClaudeSettingSources::User {
                route.enabled_plugins.clone()
            } else {
                Vec::new()
            },
            scrub: Some(ProviderScrub::new(move |text| {
                known.redact(text).into_owned()
            })),
            version: route.version.clone(),
            started: started(session),
            one_m: model.row.id.ends_with(models::ONE_M_SUFFIX) && ceiling > models::TWO_HUNDRED_K,
            report_notices: true,
            id: Some(model.row.id.clone()),
            seals: Some(Arc::clone(state.seals())),
            observer: Some(self.sessions.observer(&route.config_dir)),
            login_kind: Some(route.kind),
            ..ClaudeSessionSettings::new(
                external.wire_model.clone(),
                model.traits.clone(),
                route.program.clone(),
                route.endpoint.clone(),
                Arc::clone(&route.snapshot),
            )
        };
        Ok((
            ModelProvider::from(ClaudeSessionProvider::new(host, step).with_gate(gate)),
            self.sessions
                .permit(settings.session.max_concurrent, route.kind),
            self.sessions.notices(route),
        ))
    }
}

#[cfg(test)]
impl ExternalProviders {
    /// [`Self::with_state`] whose claude-session steps keep their scratch
    /// under `scratch`, apart from every other daemon's.
    pub(crate) fn with_state_and_scratch(state: &Path, scratch: PathBuf) -> Self {
        let mut providers = Self::with_state(state);
        providers.sessions =
            Sessions::new(state, Arc::clone(&providers.notices)).with_scratch(scratch);
        providers
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{ClaudeSessionEnabled, ClaudeTransportSetting};
    use quip_external_config::guidance::{CLAUDE_SESSION_AVAILABLE, CLAUDE_SESSION_OFF};

    const FAKE_CLAUDE: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../fixtures/fake-cli/claude"
    );
    const AUTH: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../fixtures/claude-2.1.341/auth-status"
    );
    const KEY: &str = "quip-sentinel-session-api-key-0001";
    const SETUP_TOKEN: &str = "sk-ant-oat01-quip-sentinel-session-setup-token";

    /// A temporary HOME, config dir, state, the fake `claude` on `PATH`
    /// and the daemon's providers over them.
    struct Rig {
        root: tempfile::TempDir,
        _scratch: tempfile::TempDir,
        providers: ExternalProviders,
    }

    impl Rig {
        /// `None` outside a Git checkout, such as in the crates.io package,
        /// which does not include the shared `fixtures/`; the test then
        /// skips.
        fn new() -> Option<Self> {
            let repository = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
            if !Path::new(FAKE_CLAUDE).exists() && !repository.join(".git").exists() {
                return None;
            }
            let root = tempfile::tempdir().unwrap();
            for dir in ["bin", "home", "config", "other-config", "state"] {
                std::fs::create_dir(root.path().join(dir)).unwrap();
            }
            std::fs::copy(FAKE_CLAUDE, root.path().join("bin/claude")).unwrap();
            // The auth answer the fake prints, which a test may change.
            std::fs::copy(
                format!("{AUTH}/claude-ai.json"),
                root.path().join("auth.json"),
            )
            .unwrap();
            let scratch = tempfile::Builder::new()
                .prefix("qrs")
                .tempdir_in("/tmp")
                .unwrap();
            let providers = ExternalProviders::with_state_and_scratch(
                &root.path().join("state"),
                std::fs::canonicalize(scratch.path()).unwrap().join("root"),
            );
            Some(Self {
                root,
                _scratch: scratch,
                providers,
            })
        }

        fn path(&self, name: &str) -> PathBuf {
            self.root.path().join(name)
        }

        fn answer(&self, fixture: &str) {
            std::fs::copy(format!("{AUTH}/{fixture}"), self.path("auth.json")).unwrap();
        }

        /// A chat environment with `vars` besides the rig's.
        fn environment(&self, config: &str, vars: &[(&str, &str)]) -> ChatEnvironment {
            let path = |name: &str| self.path(name).to_str().unwrap().to_owned();
            let mut variables: Vec<(OsString, OsString)> = [
                ("PATH", format!("{}:/usr/bin:/bin", path("bin"))),
                ("HOME", path("home")),
                ("CLAUDE_CONFIG_DIR", path(config)),
                ("FAKE_CLAUDE_AUTH", path("auth.json")),
                ("FAKE_CLI_LOG", path("cli.log")),
            ]
            .into_iter()
            .map(|(name, value)| (name.into(), value.into()))
            .collect();
            variables.extend(
                vars.iter()
                    .map(|(name, value)| (OsString::from(name), OsString::from(value))),
            );
            ChatEnvironment::stored(EnvironmentId::new(), self.path("home"), variables)
        }

        /// How many times `claude auth status --json` ran.
        fn auth_runs(&self) -> usize {
            std::fs::read_to_string(self.path("cli.log"))
                .unwrap_or_default()
                .lines()
                .filter(|line| line.ends_with("auth status --json"))
                .count()
        }
    }

    fn settings(
        transport: ClaudeTransportSetting,
        enabled: ClaudeSessionEnabled,
    ) -> ProvidersSettings {
        let mut settings = ProvidersSettings::default();
        settings.claude.enabled = ProviderEnabled::Auto;
        settings.claude.transport = transport;
        settings.claude.session.enabled = enabled;
        settings
    }

    /// `[providers.claude] enabled = "auto"`, every other setting at its
    /// default.
    fn defaults() -> ProvidersSettings {
        settings(ClaudeTransportSetting::Auto, ClaudeSessionEnabled::Auto)
    }

    /// What a resolution came to, as the matrix names it.
    #[derive(Debug, PartialEq, Eq)]
    enum Outcome {
        Direct,
        Session(&'static str, SessionProfile),
        /// The code, and the hint's sentence if the text ends with one.
        Guidance(&'static str, Option<&'static str>),
    }

    fn outcome(resolution: &ClaudeResolution) -> Outcome {
        match &resolution.state {
            ClaudeState::Ready(ready) => match &ready.transport {
                ClaudeTransport::Direct(_) => Outcome::Direct,
                ClaudeTransport::Session(route) => {
                    Outcome::Session(route.kind.key(), route.plan.profile)
                }
            },
            ClaudeState::Disabled { code, text } | ClaudeState::Unavailable { code, text } => {
                let hint = [CLAUDE_SESSION_AVAILABLE, CLAUDE_SESSION_OFF]
                    .into_iter()
                    .find(|hint| text.ends_with(hint.text))
                    .map(|hint| hint.code);
                Outcome::Guidance(code, hint)
            }
        }
    }

    /// A matrix row: the auth answer, the extra variables, the settings,
    /// the outcome and whether `claude auth status` runs.
    type Case = (
        &'static str,
        &'static [(&'static str, &'static str)],
        ClaudeTransportSetting,
        ClaudeSessionEnabled,
        Outcome,
        bool,
    );

    /// The transport rule in the daemon (CT §3.1, §3.2): each verdict under
    /// each `transport` and `session.enabled`. The subscription kinds are on
    /// by default, the opt-in kinds need `on` (or the forced transport), a
    /// usable credential goes direct unless forced, and with the kill
    /// switch or `transport = "direct"` nothing spawns: not `claude auth
    /// status`, and no session route that could run `claude -p`.
    #[test]
    fn selection_matrix_by_verdict_transport_and_session_enabled() {
        use ClaudeSessionEnabled::{Auto, Off, On};
        use ClaudeTransportSetting::{ClaudeSession, Direct};
        let auto = ClaudeTransportSetting::Auto;
        let Some(rig) = Rig::new() else {
            return;
        };
        let cases: &[Case] = &[
            // A claude.ai login, found only by asking Claude Code.
            (
                "claude-ai.json",
                &[],
                auto,
                Auto,
                Outcome::Session("subscription", SessionProfile::UserConfig),
                true,
            ),
            (
                "claude-ai.json",
                &[],
                auto,
                On,
                Outcome::Session("subscription", SessionProfile::UserConfig),
                true,
            ),
            (
                "claude-ai.json",
                &[],
                ClaudeSession,
                Auto,
                Outcome::Session("subscription", SessionProfile::UserConfig),
                true,
            ),
            (
                "claude-ai.json",
                &[],
                auto,
                Off,
                Outcome::Guidance("claude.no_usable_credential", None),
                false,
            ),
            (
                "claude-ai.json",
                &[],
                Direct,
                Auto,
                Outcome::Guidance("claude.no_usable_credential", None),
                false,
            ),
            // A setup token in the environment.
            (
                "none.json",
                &[("CLAUDE_CODE_OAUTH_TOKEN", SETUP_TOKEN)],
                auto,
                Auto,
                Outcome::Session("setup_token", SessionProfile::Isolated),
                false,
            ),
            (
                "none.json",
                &[("CLAUDE_CODE_OAUTH_TOKEN", SETUP_TOKEN)],
                auto,
                Off,
                Outcome::Guidance("claude.setup_token", Some("claude.session_off")),
                false,
            ),
            (
                "none.json",
                &[("CLAUDE_CODE_OAUTH_TOKEN", SETUP_TOKEN)],
                Direct,
                Auto,
                Outcome::Guidance("claude.setup_token", None),
                false,
            ),
            // A key Claude Code keeps: opt-in.
            (
                "login-managed-key.json",
                &[],
                auto,
                Auto,
                Outcome::Guidance("claude.keychain_key", Some("claude.session_available")),
                true,
            ),
            (
                "login-managed-key.json",
                &[],
                auto,
                On,
                Outcome::Session("keychain_key", SessionProfile::UserConfig),
                true,
            ),
            (
                "login-managed-key.json",
                &[],
                ClaudeSession,
                Auto,
                Outcome::Session("keychain_key", SessionProfile::UserConfig),
                true,
            ),
            (
                "login-managed-key.json",
                &[],
                ClaudeSession,
                Off,
                Outcome::Guidance("claude.no_usable_credential", None),
                false,
            ),
            // A usable credential.
            (
                "claude-ai.json",
                &[("ANTHROPIC_API_KEY", KEY)],
                auto,
                Auto,
                Outcome::Direct,
                false,
            ),
            (
                "claude-ai.json",
                &[("ANTHROPIC_API_KEY", KEY)],
                auto,
                On,
                Outcome::Direct,
                false,
            ),
            (
                "claude-ai.json",
                &[("ANTHROPIC_API_KEY", KEY)],
                ClaudeSession,
                Auto,
                Outcome::Session("forced", SessionProfile::UserConfig),
                false,
            ),
            (
                "claude-ai.json",
                &[("ANTHROPIC_API_KEY", KEY)],
                ClaudeSession,
                Off,
                Outcome::Direct,
                false,
            ),
            // Signed out: guidance, hidden under `enabled = "auto"`.
            (
                "none.json",
                &[],
                auto,
                Auto,
                Outcome::Guidance("claude.none", None),
                true,
            ),
        ];
        for (index, (fixture, vars, transport, enabled, expected, asks)) in cases.iter().enumerate()
        {
            rig.answer(fixture);
            let before = rig.auth_runs();
            // No answer is reused from an earlier case.
            rig.providers.profile_checks.clear();
            let environment = rig.environment("config", vars);
            let resolution =
                rig.providers
                    .claude(&environment, &settings(*transport, *enabled), index as u64);
            assert_eq!(
                outcome(&resolution),
                *expected,
                "case {index}: {fixture} {vars:?} {transport:?} {enabled:?}"
            );
            assert_eq!(
                rig.auth_runs() - before,
                usize::from(*asks),
                "case {index}: claude auth status runs"
            );
            if let Outcome::Session(..) = expected {
                let status = resolution.status();
                assert_eq!(status.state, ProviderState::Ready);
                assert_eq!(status.endpoint, SESSION_LABEL);
                assert!(status.credentials.is_empty());
                let transport = status.transport.unwrap();
                assert_eq!(transport.transport, TRANSPORT);
                assert!(
                    resolution
                        .models()
                        .iter()
                        .all(|model| { model.external().endpoint_label == SESSION_LABEL })
                );
            }
            // The guidance names no credential value.
            let text = format!("{:?}", resolution.status());
            assert!(!text.contains(KEY) && !text.contains(SETUP_TOKEN), "{text}");
        }
    }

    /// Routes a chat on `resolution`'s first model.
    fn route(
        providers: &ExternalProviders,
        environment: &ChatEnvironment,
        session: SessionId,
        resolution: &ClaudeResolution,
    ) -> InferenceRoute {
        let model = &resolution.models()[0];
        match providers.route(
            environment,
            session,
            resolution,
            model,
            &ChatModelPreferences::default(),
            ContextOverrides::default(),
        ) {
            Routing::Ready(route) => *route,
            Routing::Blocked(reason) => panic!("blocked: {reason}"),
        }
    }

    /// The one-time notice (CT §3.3): a route carries it, and the request
    /// goes ahead, until a client is handed a preview that holds it; then
    /// never again for that config dir, kind and version, even in a new
    /// daemon. Another config dir or kind carries its own. It names what
    /// the transport does, the plan's usage, the policy links and the
    /// switch.
    #[test]
    fn the_notice_shows_once_per_config_dir_kind_and_version_and_never_blocks() {
        let Some(rig) = Rig::new() else {
            return;
        };
        let settings = defaults();
        let environment = rig.environment("config", &[]);
        let resolution = rig.providers.claude(&environment, &settings, 0);
        let session = SessionId::new();
        let first = route(&rig.providers, &environment, session, &resolution);
        assert_eq!(first.notices.len(), 1);
        let notice = &first.notices[0];
        for part in [
            "Claude subscription",
            "`claude -p`",
            "usage limits",
            "https://code.claude.com/docs/en/legal-and-compliance",
            "https://code.claude.com/docs/en/agent-sdk/overview",
            "[providers.claude.session] enabled = \"off\"",
            "quip settings edit",
        ] {
            assert!(notice.contains(part), "{part}: {notice}");
        }
        assert!(
            notice.contains(
                &quip_external_config::label(&rig.path("config"), &environment.view())
                    .as_str()
                    .to_owned()
            )
        );
        // Not delivered yet: the next route carries it again.
        let again = route(&rig.providers, &environment, session, &resolution);
        assert_eq!(again.notices, first.notices);
        rig.providers.notices_delivered(&again.notices);
        assert!(
            route(&rig.providers, &environment, session, &resolution)
                .notices
                .is_empty()
        );
        // Another chat in the same config dir doesn't see it again.
        assert!(
            route(&rig.providers, &environment, SessionId::new(), &resolution)
                .notices
                .is_empty()
        );

        // Another config dir carries its own.
        let other = rig.environment("other-config", &[]);
        let other_resolution = rig.providers.claude(&other, &settings, 0);
        let other_route = route(&rig.providers, &other, session, &other_resolution);
        assert_eq!(other_route.notices.len(), 1);
        assert_ne!(other_route.notices, first.notices);

        // Another kind in the first config dir carries its own.
        rig.answer("none.json");
        let token = rig.environment("config", &[("CLAUDE_CODE_OAUTH_TOKEN", SETUP_TOKEN)]);
        let token_resolution = rig.providers.claude(&token, &settings, 0);
        let token_route = route(&rig.providers, &token, session, &token_resolution);
        assert_eq!(token_route.notices.len(), 1);
        assert!(token_route.notices[0].contains("CLAUDE_CODE_OAUTH_TOKEN belongs to"));
        assert!(!token_route.notices[0].contains(SETUP_TOKEN));

        // A new daemon over the same state remembers; a new version shows
        // again.
        let restarted = ExternalProviders::with_state(&rig.path("state"));
        let config = rig.path("config");
        let key = |version| NoticeKey {
            scope: NOTICE_SCOPE,
            home: &config,
            kind: "subscription",
            version,
        };
        assert!(!restarted.notices.due(&key(NOTICE_VERSION)));
        assert!(restarted.notices.due(&key(NOTICE_VERSION + 1)));
    }

    /// The route's step settings (CT §3.4, §4.3, §9): the profile per kind,
    /// the chat's start date, the permit per kind, the resolution's
    /// scrubber, the gate's notices in the stream and the observer.
    #[test]
    fn a_session_route_carries_the_profile_date_permit_and_observer() {
        let Some(rig) = Rig::new() else {
            return;
        };
        let settings = defaults();
        let environment = rig.environment("config", &[]);
        let resolution = rig.providers.claude(&environment, &settings, 0);
        let session = SessionId::new();
        let routed = route(&rig.providers, &environment, session, &resolution);
        let ModelProvider::ClaudeSession(provider) = &routed.provider else {
            panic!("expected a claude-session provider");
        };
        let step = provider.settings();
        assert_eq!(step.profile, Profile::UserConfig);
        assert_eq!(step.setting_sources, ClaudeSettingSources::None);
        assert_eq!(step.started, started(session));
        assert!(step.started.as_deref().is_some_and(|date| date.len() == 10));
        assert!(step.report_notices && step.observer.is_some() && step.scrub.is_some());
        assert_eq!(step.login_kind, Some(LoginKind::Subscription));
        assert_eq!(step.version.as_deref(), Some("2.1.341"));
        assert_eq!(routed.permit.available_permits(), 2);

        rig.answer("none.json");
        let token = rig.environment("config", &[("CLAUDE_CODE_OAUTH_TOKEN", SETUP_TOKEN)]);
        let token_resolution = rig.providers.claude(&token, &settings, 0);
        let routed = route(&rig.providers, &token, session, &token_resolution);
        let ModelProvider::ClaudeSession(provider) = &routed.provider else {
            panic!("expected a claude-session provider");
        };
        assert!(matches!(
            provider.settings().profile,
            Profile::Isolated { .. }
        ));

        // Permits: 2 for the subscription kinds, 4 otherwise, or
        // max_concurrent.
        let sessions = &rig.providers.sessions;
        let plan = sessions.permit(0, LoginKind::SetupToken);
        assert_eq!(plan.available_permits(), 2);
        assert_eq!(
            sessions
                .permit(0, LoginKind::KeychainKey)
                .available_permits(),
            4
        );
        assert_eq!(sessions.permit(0, LoginKind::Direct).available_permits(), 4);
        assert_eq!(
            sessions
                .permit(3, LoginKind::Subscription)
                .available_permits(),
            3
        );
        // Routes of other kinds in between leave the subscription kinds
        // their one semaphore of 2, held permits included (CT §13).
        let held = plan.clone().try_acquire_owned().unwrap();
        for kind in [LoginKind::Direct, LoginKind::KeychainKey] {
            sessions.permit(0, kind);
            let again = sessions.permit(0, LoginKind::Subscription);
            assert!(Arc::ptr_eq(&plan, &again));
            assert_eq!(again.available_permits(), 1);
        }
        drop(held);
    }

    /// The route-path refinement (CT §3.1): `claude auth status --json` runs
    /// once per binary, config dir and environment while its answer stands,
    /// however often the chat resolves, and again once a step there was
    /// refused for its login.
    #[test]
    fn auth_status_is_cached_and_asked_again_after_a_refused_login() {
        let Some(rig) = Rig::new() else {
            return;
        };
        let settings = defaults();
        let environment = rig.environment("config", &[]);
        let resolution = rig.providers.claude(&environment, &settings, 0);
        assert_eq!(
            outcome(&resolution),
            Outcome::Session("subscription", SessionProfile::UserConfig)
        );
        assert_eq!(rig.auth_runs(), 1);
        // New settings generations resolve again but reuse the answer.
        for generation in 1..4 {
            rig.providers.claude(&environment, &settings, generation);
        }
        assert_eq!(rig.auth_runs(), 1);
        // The user signs out; a step is refused for its login.
        rig.answer("none.json");
        rig.providers
            .sessions
            .observer(&rig.path("config"))
            .signed_out();
        let resolution = rig.providers.claude(&environment, &settings, 3);
        assert_eq!(rig.auth_runs(), 2);
        assert_eq!(outcome(&resolution), Outcome::Guidance("claude.none", None));
        // And signs in again: the answer stands until the next refusal.
        rig.answer("claude-ai.json");
        rig.providers.claude(&environment, &settings, 4);
        assert_eq!(rig.auth_runs(), 2);
        // Another config dir's refusal leaves this one's answer alone.
        rig.providers
            .sessions
            .observer(&rig.path("other-config"))
            .signed_out();
        rig.providers.claude(&environment, &settings, 5);
        assert_eq!(rig.auth_runs(), 2);
    }

    /// A binary whose every step the gate would refuse makes the chat's
    /// Claude unavailable with the gate's code, as `quip provider` says it
    /// (CT §12.3): a version older than the minimum, or a failed
    /// calibration record that the version doesn't replace.
    #[test]
    fn a_binary_the_gate_blocks_makes_the_session_unavailable() {
        let Some(rig) = Rig::new() else {
            return;
        };
        let old = rig.environment("config", &[("FAKE_CLAUDE_VERSION", "2.1.100")]);
        let resolution = rig.providers.claude(&old, &defaults(), 0);
        assert_eq!(
            outcome(&resolution),
            Outcome::Guidance("claude.session_version", None)
        );

        let failed = |version: &str| {
            let rig = Rig::new().expect("the fixtures were found above");
            let identity = wire::BinaryIdentity::of(&rig.path("bin/claude")).unwrap();
            let gate = rig.providers.sessions.gate.as_ref().unwrap();
            std::fs::create_dir_all(gate.store().directory()).unwrap();
            gate.store()
                .save(&wire::CalibrationRecord {
                    version: "2.1.340".into(),
                    identity: identity.hash,
                    path_hash: identity.path_hash,
                    quip: env!("CARGO_PKG_VERSION").into(),
                    passed: false,
                    failures: vec!["resend probe".into()],
                    ..wire::CalibrationRecord::default()
                })
                .unwrap();
            let environment = rig.environment("config", &[("FAKE_CLAUDE_VERSION", version)]);
            outcome(&rig.providers.claude(&environment, &defaults(), 0))
        };
        assert_eq!(
            failed("2.1.340"),
            Outcome::Guidance("claude.session_calibration_failed", None)
        );
        // Another version behind the same path calibrates again.
        assert_eq!(
            failed("2.1.341"),
            Outcome::Session("subscription", SessionProfile::UserConfig)
        );
    }

    /// Rate-limit events (CT §11.3): each window's utilization reaches the
    /// status as the plan's usage, the five-hour window first and the
    /// most-used weekly one second, and a warning is shown once per window
    /// and reset, by the first step whose events reach a user.
    #[test]
    fn rate_limit_events_reach_the_status_and_warn_once_per_window() {
        let Some(rig) = Rig::new() else {
            return;
        };
        let environment = rig.environment("config", &[]);
        let resolution = rig.providers.claude(&environment, &defaults(), 0);
        let observer = rig.providers.sessions.observer(&rig.path("config"));
        let info = |status: &str, window: &str, utilization: u32, resets: u64| RateLimitInfo {
            status: Some(status.into()),
            resets_at_ms: Some(resets),
            window: Some(window.into()),
            utilization: Some(utilization),
        };
        assert_eq!(resolution.status().transport.unwrap().plan_usage, None);
        assert_eq!(
            observer.rate_limit(&info("allowed", "five_hour", 62, 1), true),
            None
        );
        // A summary or compaction step, whose events reach no one, keeps the
        // usage but leaves the warning for a step that shows it.
        assert_eq!(
            observer.rate_limit(&info("allowed_warning", "seven_day", 80, 2), false),
            None
        );
        let warning = observer
            .rate_limit(&info("allowed_warning", "seven_day", 81, 2), true)
            .unwrap();
        assert!(
            warning.starts_with("Claude usage is at 81% of your weekly limit"),
            "{warning}"
        );
        assert_eq!(
            observer.rate_limit(&info("allowed_warning", "seven_day", 85, 2), true),
            None
        );
        assert!(
            observer
                .rate_limit(&info("allowed_warning", "seven_day", 90, 3), true)
                .is_some()
        );
        observer.rate_limit(&info("allowed", "seven_day_opus", 40, 4), false);
        let transport = resolution.status().transport.unwrap();
        assert_eq!(transport.kind, "subscription");
        assert_eq!(transport.login, "Claude subscription");
        assert_eq!(
            transport.plan_usage,
            Some(PlanUsage {
                primary_percent: Some(62),
                secondary_percent: Some(90),
            })
        );
        // Another config dir's usage is its own.
        let other = rig.providers.sessions.observer(&rig.path("other-config"));
        other.rate_limit(&info("allowed", "five_hour", 10, 1), true);
        assert_eq!(
            resolution
                .status()
                .transport
                .unwrap()
                .plan_usage
                .unwrap()
                .primary_percent,
            Some(62)
        );
    }

    /// Answers every request with the 503 a gateway that serves only
    /// Claude Code gives Quip.
    async fn refusing_gateway() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buffer = vec![0; 64 * 1024];
                    let _ = stream.read(&mut buffer).await;
                    let body = "Service temporarily unavailable";
                    let _ = stream
                        .write_all(
                            format!(
                                "HTTP/1.1 503 Service Unavailable\r\ncontent-type: text/plain\r\n\
                                 content-length: {}\r\nconnection: close\r\n\r\n{body}",
                                body.len()
                            )
                            .as_bytes(),
                        )
                        .await;
                });
            }
        });
        format!("http://{address}")
    }

    /// A custom endpoint's chats keep the claude-session route for the same
    /// configuration in reserve (the gateway fallback). Once a refused
    /// request was answered there, the choice is kept in Quip's state, the
    /// chat's requests go through the session with the one-time notice
    /// until a client has it, and the status says why; `quip provider check
    /// claude` takes it back. With `transport = "direct"` or the session
    /// transport off there is no fallback, and a refused request whose
    /// session can't start fails as the gateway answered it, remembering
    /// nothing.
    #[tokio::test]
    async fn a_gateway_that_refuses_quip_is_remembered_and_served_through_the_session() {
        use quip_models::wire::anthropic::RefusalFallback;
        let Some(rig) = Rig::new() else {
            return;
        };
        let gateway = refusing_gateway().await;
        let environment = rig.environment(
            "config",
            &[
                ("ANTHROPIC_BASE_URL", &gateway),
                ("ANTHROPIC_AUTH_TOKEN", KEY),
            ],
        );
        let routes_file = rig.path("state").join(super::super::gateway::ROUTES_FILE);
        let fallback_of = |resolution: &ClaudeResolution| match &resolution.state {
            ClaudeState::Ready(ready) => {
                assert!(matches!(ready.transport, ClaudeTransport::Direct(_)));
                ready
                    .fallback
                    .as_deref()
                    .map(|fallback| (fallback.key.clone(), fallback.remembered))
            }
            _ => panic!("{:?}", resolution.status()),
        };
        let resolution = rig.providers.claude(&environment, &defaults(), 0);
        let (key, remembered) = fallback_of(&resolution).expect("a session in reserve");
        assert!(!remembered);
        assert_eq!(key.credential, "ANTHROPIC_AUTH_TOKEN (environment)");
        assert!(!format!("{key:?}").contains(KEY));
        assert!(resolution.status().transport.is_none());
        let session = SessionId::new();
        let direct = route(&rig.providers, &environment, session, &resolution);
        assert!(
            matches!(&direct.provider, ModelProvider::Anthropic(provider) if provider.has_fallback())
        );

        // Neither `transport = "direct"` nor the session switched off keeps
        // one.
        for settings in [
            settings(ClaudeTransportSetting::Direct, ClaudeSessionEnabled::Auto),
            settings(ClaudeTransportSetting::Auto, ClaudeSessionEnabled::Off),
        ] {
            let resolution = rig.providers.claude(&environment, &settings, 1);
            assert_eq!(fallback_of(&resolution), None);
        }

        // The refused request was answered through the session: the route
        // is remembered, and the notice comes with it once.
        let refused = super::super::RefusedGateway {
            provider: direct.provider.clone(),
            routes: Arc::clone(&rig.providers.gateway),
            key: key.clone(),
            notices: Arc::clone(&rig.providers.notices),
        };
        let fallback = refused.refused("127.0.0.1").unwrap();
        let notice = "Claude gateway 127.0.0.1 refuses Quip's direct requests; using the claude CLI session instead.";
        assert_eq!((fallback.answered)(), vec![notice.to_owned()]);
        let text = std::fs::read_to_string(&routes_file).unwrap();
        assert!(!text.contains(KEY), "{text}");

        let resolution = rig.providers.claude(&environment, &defaults(), 0);
        assert_eq!(fallback_of(&resolution), Some((key.clone(), true)));
        let transport = resolution.status().transport.unwrap();
        assert_eq!(transport.kind, "gateway_refused");
        assert_eq!(
            transport.login,
            "the claude CLI session, since 127.0.0.1 refuses Quip's direct requests"
        );
        let first = route(&rig.providers, &environment, session, &resolution);
        assert!(matches!(first.provider, ModelProvider::ClaudeSession(_)));
        assert_eq!(first.notices, [notice]);
        rig.providers.notices_delivered(&first.notices);
        let again = route(&rig.providers, &environment, session, &resolution);
        assert!(matches!(again.provider, ModelProvider::ClaudeSession(_)));
        assert!(again.notices.is_empty(), "{:?}", again.notices);

        // `quip provider check claude` takes it back: the gateway is tried
        // directly again.
        let taken = super::super::gateway::take_routes(&rig.path("state"));
        assert_eq!(taken.len(), 1);
        assert_eq!(taken[0].host, "127.0.0.1");
        let resolution = rig.providers.claude(&environment, &defaults(), 0);
        assert_eq!(fallback_of(&resolution), Some((key, false)));

        // The gateway refuses, and the fake `claude`, which runs no steps,
        // can't serve the request: it fails as the gateway answered it.
        let direct = route(&rig.providers, &environment, session, &resolution);
        let request = quip_models::CompletionRequest {
            messages: vec![quip_models::RequestMessage::user("hi")],
            ..quip_models::CompletionRequest::default()
        };
        let error = direct.provider.stream(request).await.unwrap_err();
        assert_eq!(
            error.transient,
            Some(quip_models::TransientCause::ServerError),
            "{error:?}"
        );
        assert!(!routes_file.exists());
    }
}
