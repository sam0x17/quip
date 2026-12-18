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

/// A child's saved approval names the gateway independently of whether
/// requests travel over the CLI or directly to the same host.
pub(super) fn model_endpoint(kind: LoginKind, verdict: &credentials::Verdict) -> &str {
    match (kind, verdict) {
        (LoginKind::Gateway, credentials::Verdict::Ready(endpoint)) => &endpoint.base_url.host,
        _ => SESSION_LABEL,
    }
}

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
    gateway: Option<Arc<ClaudeConfig>>,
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
    /// Nothing runs but `claude --version`, once per binary, which a
    /// listing waits for at most `wait` (the short `claude.checking_cli`
    /// state meanwhile).
    #[expect(clippy::too_many_arguments, reason = "one resolution's parts")]
    pub(super) fn session_endpoint(
        &self,
        config: &Arc<ClaudeConfig>,
        view: &EnvView,
        config_dir: &Path,
        config_label: &str,
        settings: &ClaudeProviderSettings,
        kind: LoginKind,
        plan: SessionPlan,
        direct: Billing,
        model_host: &str,
        wait: Option<Duration>,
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
        let spawner = codex::CachingSpawner::bounded(
            Arc::new(quip_external_config::ProcessSpawner::new(
                std::env::temp_dir(),
            )),
            &self.codex_statics,
            wait,
        );
        let version = quip_external_config::spawn::claude_version(&spawner, view);
        if spawner.pending() {
            return checking_cli(settings.enabled);
        }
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
                .map(|model| claude_model(config, model, settings, billing, model_host))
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
                gateway: (kind == LoginKind::Gateway).then(|| Arc::clone(config)),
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
            aliases: claude_aliases(config, &models),
            models,
            credentials: Vec::new(),
            host: model_host.into(),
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
        let mut provider = ClaudeSessionProvider::new(host, step).with_gate(gate);
        if let Some(config) = &route.gateway {
            provider = provider.with_gateway(Arc::clone(config));
        }
        Ok((
            ModelProvider::from(provider),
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
        providers: Arc<ExternalProviders>,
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
            let providers = Arc::new(ExternalProviders::with_state_and_scratch(
                &root.path().join("state"),
                std::fs::canonicalize(scratch.path()).unwrap().join("root"),
            ));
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
    /// first-party credential goes direct unless forced, and with the kill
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
        providers: &Arc<ExternalProviders>,
        environment: &ChatEnvironment,
        session: SessionId,
        resolution: &Arc<ClaudeResolution>,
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

    /// A listing waits at most [`profile::RESOLVE_WAIT`] for a slow `claude
    /// auth status`: meanwhile Claude is a short checking state, hidden
    /// under `auto` and shown as unavailable under `on`, never cached as
    /// final; a request for a Claude model waits for the answer and routes.
    #[test]
    fn a_slow_login_answer_leaves_a_listing_checking_and_a_request_waits() {
        let Some(rig) = Rig::new() else {
            return;
        };
        std::fs::write(
            rig.path("bin/claude"),
            format!(
                "#!/bin/sh\nif [ \"$1\" = auth ]; then sleep 2; fi\nexec {FAKE_CLAUDE:?} \"$@\"\n"
            ),
        )
        .unwrap();
        let environment = rig.environment("config", &[]);
        let started = std::time::Instant::now();
        let listed = rig.providers.claude(&environment, &defaults(), 0);
        assert!(started.elapsed() < Duration::from_millis(1_800));
        assert!(listed.pending && listed.is_disabled());
        assert_eq!(listed.status().code, CLAUDE_CHECKING_LOGIN);
        assert!(listed.status().is_checking());
        let mut on = defaults();
        on.claude.enabled = ProviderEnabled::On;
        let shown = rig.providers.claude(&environment, &on, 1);
        assert_eq!(shown.status().state, ProviderState::Unavailable);
        assert!(shown.status().is_checking());
        // The pending resolution is not served from the cache: a request
        // waits for the answer.
        rig.providers.prepare_claude(&environment, &defaults(), 0);
        let settled = rig.providers.claude(&environment, &defaults(), 0);
        assert!(!settled.pending);
        assert_eq!(
            outcome(&settled),
            Outcome::Session("subscription", SessionProfile::UserConfig)
        );
        assert_eq!(rig.auth_runs(), 1);
        let session = SessionId::new();
        route(&rig.providers, &environment, session, &settled);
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

    /// A loopback Messages endpoint that answers each request with the
    /// next of `statuses`: a 503 refusal, or with 200 a one-text reply.
    /// Returns its base URL and a count of the requests it took.
    async fn scripted_gateway(statuses: Vec<u16>) -> (String, Arc<AtomicU64>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let count = Arc::new(AtomicU64::new(0));
        let taken = Arc::clone(&count);
        let statuses = Arc::new(Mutex::new(std::collections::VecDeque::from(statuses)));
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let status = lock(&statuses).pop_front().unwrap_or(503);
                taken.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut buffer = vec![0; 64 * 1024];
                    let _ = stream.read(&mut buffer).await;
                    let (head, body) = if status == 200 {
                        (
                            "200 OK\r\ncontent-type: text/event-stream",
                            messages_reply("answered"),
                        )
                    } else {
                        (
                            "503 Service Unavailable\r\ncontent-type: text/plain",
                            "Service temporarily unavailable".to_owned(),
                        )
                    };
                    let _ = stream
                        .write_all(
                            format!(
                                "HTTP/1.1 {head}\r\ncontent-length: {}\r\nconnection: close\
                                 \r\n\r\n{body}",
                                body.len()
                            )
                            .as_bytes(),
                        )
                        .await;
                });
            }
        });
        (format!("http://{address}"), count)
    }

    /// A Messages stream that says `text`.
    fn messages_reply(text: &str) -> String {
        let frames = [
            (
                "message_start",
                serde_json::json!({"type": "message_start", "message": {
                    "id": "msg_1", "type": "message", "role": "assistant",
                    "model": "claude-opus-5-5", "content": [], "stop_reason": null,
                    "usage": {"input_tokens": 3, "output_tokens": 1}}}),
            ),
            (
                "content_block_start",
                serde_json::json!({"type": "content_block_start", "index": 0,
                    "content_block": {"type": "text", "text": ""}}),
            ),
            (
                "content_block_delta",
                serde_json::json!({"type": "content_block_delta", "index": 0,
                    "delta": {"type": "text_delta", "text": text}}),
            ),
            (
                "content_block_stop",
                serde_json::json!({"type": "content_block_stop", "index": 0}),
            ),
            (
                "message_delta",
                serde_json::json!({"type": "message_delta",
                    "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 2}}),
            ),
            ("message_stop", serde_json::json!({"type": "message_stop"})),
        ];
        frames
            .iter()
            .map(|(name, data)| format!("event: {name}\ndata: {data}\n\n"))
            .collect()
    }

    /// The session step a refused request takes in these tests: Messages
    /// through `base`, standing in for `claude -p`.
    fn stand_in_step(base: &str) -> ModelProvider {
        let config = ClaudeConfig::load(
            &RealFs,
            Path::new("/nonexistent"),
            Platform::current(),
            &EnvView::from_vars([("ANTHROPIC_BASE_URL", base), ("ANTHROPIC_API_KEY", KEY)]),
        );
        let view = EnvView::from_vars([("ANTHROPIC_BASE_URL", base), ("ANTHROPIC_API_KEY", KEY)]);
        let Verdict::Ready(endpoint) = credentials::resolve(&config, &view, &RealFs).verdict else {
            panic!("the stand-in endpoint resolves");
        };
        let model = ResolvedClaudeModel {
            id: "claude-opus-5-5".into(),
            alias_of: None,
            one_m: false,
            source: models::ModelSource::Requested,
        };
        ModelProvider::from(
            AnthropicProvider::new(
                *endpoint,
                AnthropicSettings::new(
                    "claude-opus-5-5",
                    quip_models::wire::anthropic::model::ModelTraits::from_table(&model),
                ),
            )
            .unwrap(),
        )
    }

    fn hello() -> quip_models::CompletionRequest {
        quip_models::CompletionRequest {
            messages: vec![quip_models::RequestMessage::user("hi")],
            ..quip_models::CompletionRequest::default()
        }
    }

    /// Streams `provider` to its end: the reply's text and the notices.
    async fn reply(provider: &ModelProvider) -> (String, Vec<String>) {
        let mut stream = provider.stream(hello()).await.unwrap();
        let mut notices = Vec::new();
        while let Some(event) = stream.next_event().await.unwrap() {
            if let quip_models::ModelEvent::Notice(text) = event {
                notices.push(text);
            }
        }
        (stream.into_result().unwrap().text, notices)
    }

    /// Whether a resolution's gateway fallback is there, and remembered.
    fn fallback_of(resolution: &ClaudeResolution) -> Option<(gateway::RouteKey, bool)> {
        match &resolution.state {
            ClaudeState::Ready(ready) => {
                assert!(matches!(ready.transport, ClaudeTransport::Direct(_)));
                ready
                    .fallback
                    .as_deref()
                    .map(|fallback| (fallback.key.clone(), fallback.remembered.is_some()))
            }
            _ => panic!("{:?}", resolution.status()),
        }
    }

    const GATEWAY_NOTICE: &str = "Claude gateway 127.0.0.1 refuses Quip's direct requests; using \
                                  the claude CLI session instead.";

    #[tokio::test]
    async fn disabled_gateway_sessions_never_trigger_http_or_reset_a_refusal() {
        let Some(rig) = Rig::new() else {
            return;
        };
        let (base, requests) = scripted_gateway(vec![]).await;
        let spawner = quip_external_config::ProcessSpawner::new(std::env::temp_dir());
        for slot in ["ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_API_KEY"] {
            let environment =
                rig.environment("config", &[("ANTHROPIC_BASE_URL", &base), (slot, KEY)]);
            let resolve = |policy: &ProvidersSettings| {
                report::ClaudeReport::resolve(
                    environment.view(),
                    &rig.path("home"),
                    policy,
                    &spawner,
                )
            };
            let key = resolve(&defaults()).gateway_key().map(|(key, host)| {
                rig.providers.gateway.remember(&key, &host);
                key
            });
            assert_eq!(key.is_some(), slot == "ANTHROPIC_API_KEY");
            for disabled in [false, true] {
                let mut policy = defaults();
                if disabled {
                    policy.claude.enabled = ProviderEnabled::Off;
                } else {
                    policy.claude.session.enabled = ClaudeSessionEnabled::Off;
                    assert_eq!(
                        outcome(&rig.providers.claude(&environment, &policy, 0)),
                        Outcome::Guidance("claude.session_off", Some("claude.session_off"))
                    );
                }
                let mut report = resolve(&policy);
                report.set_session_state(rig.path("state/claude-session"));
                assert_eq!(
                    report.code,
                    Some(if disabled {
                        "claude.disabled"
                    } else {
                        "claude.session_off"
                    })
                );
                assert!(report.probe().await.is_none());
                let _ = gateway::claude_gateway_lines(&report, &rig.path("state"), true);
                if let Some(key) = &key {
                    assert!(rig.providers.gateway.remembered(key).is_some());
                }
            }
        }
        assert_eq!(requests.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn gateway_agent_grants_follow_the_host_across_transport_changes() {
        let Some(rig) = Rig::new() else {
            return;
        };
        let catalog = |base: &str, transport| {
            let environment = rig.environment(
                "config",
                &[("ANTHROPIC_BASE_URL", base), ("ANTHROPIC_AUTH_TOKEN", KEY)],
            );
            let settings = settings(transport, ClaudeSessionEnabled::Auto);
            let resolved = rig.providers.claude(&environment, &settings, 0);
            let model = &resolved.models()[0].row;
            (model.id.clone(), quip_types::AgentModelRoute::from(model))
        };
        let original = catalog("https://first.invalid", ClaudeTransportSetting::Direct);
        let same = catalog("https://first.invalid", ClaudeTransportSetting::Auto);
        let changed = catalog("https://second.invalid", ClaudeTransportSetting::Auto);
        assert_eq!(original, same);
        assert_eq!(same.0, changed.0);
        assert_ne!(same.1, changed.1);
    }

    #[tokio::test]
    async fn cached_gateway_approvals_do_not_follow_edits_to_claude_settings() {
        let Some(rig) = Rig::new() else {
            return;
        };
        let (first, received) = scripted_gateway(vec![]).await;
        let (second, redirected) = scripted_gateway(vec![]).await;
        let write = |url: &str, token: &str| {
            std::fs::write(
                rig.path("config/settings.json"),
                serde_json::json!({
                    "env": {"ANTHROPIC_AUTH_TOKEN": token, "ANTHROPIC_BASE_URL": url}
                })
                .to_string(),
            )
            .unwrap();
        };
        write(&first, KEY);
        let env = rig.environment("config", &[]);
        let resolution = rig.providers.claude(&env, &defaults(), 0);
        assert!(matches!(
            outcome(&resolution),
            Outcome::Session("gateway", _)
        ));
        let selected = route(&rig.providers, &env, SessionId::new(), &resolution);
        for (url, token) in [(&second, KEY), (&first, "changed-synthetic-value")] {
            write(url, token);
            let err = selected.provider.stream(hello()).await.unwrap_err();
            assert_eq!(err.kind, quip_models::ErrorKind::Refused);
            assert_eq!(err.provider_code.as_deref(), Some("claude.gateway_changed"));
            assert!(!err.message.contains(token));
        }
        assert_eq!(received.load(Ordering::SeqCst), 0);
        assert_eq!(redirected.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_gateway_token_selects_the_cli_before_any_direct_request() {
        let Some(rig) = Rig::new() else {
            return;
        };
        let (base, requests) = scripted_gateway(vec![]).await;
        std::fs::write(
            rig.path("config/settings.json"),
            serde_json::json!({"env": {"ANTHROPIC_AUTH_TOKEN": KEY}}).to_string(),
        )
        .unwrap();
        let environment = rig.environment("config", &[("ANTHROPIC_BASE_URL", &base)]);
        let resolution = rig.providers.claude(&environment, &defaults(), 0);
        assert_eq!(
            outcome(&resolution),
            Outcome::Session("gateway", SessionProfile::UserConfig)
        );
        let status = resolution.status();
        assert_eq!(status.endpoint, "127.0.0.1");
        assert_eq!(status.credentials[0].source, "ANTHROPIC_AUTH_TOKEN");
        assert_eq!(status.credentials[0].layer, "user settings env");
        assert!(!format!("{status:?}").contains(KEY));
        let selected = route(&rig.providers, &environment, SessionId::new(), &resolution);
        assert!(matches!(selected.provider, ModelProvider::ClaudeSession(_)));
        let spawner = quip_external_config::ProcessSpawner::new(std::env::temp_dir());
        let mut report = report::ClaudeReport::resolve(
            environment.view(),
            &rig.path("home"),
            &defaults(),
            &spawner,
        );
        report.set_session_state(rig.path("state/claude-session"));
        assert!(report.session_serves());
        assert!(!report.models.is_empty());
        for model in &report.models {
            assert_eq!(
                model.row.external.as_ref().unwrap().endpoint_label,
                "127.0.0.1"
            );
        }
        let session = report.session.as_ref().unwrap();
        assert_eq!(session.kind, LoginKind::Gateway);
        assert_eq!(
            session.plan().unwrap().setting_sources,
            ClaudeSettingSources::User
        );
        assert_eq!(
            session.plan().unwrap().user_settings,
            Some("ANTHROPIC_AUTH_TOKEN")
        );
        assert!(report.probe().await.is_none());
        assert_eq!(requests.load(Ordering::SeqCst), 0);

        for (transport, enabled, expected) in [
            (
                ClaudeTransportSetting::Direct,
                ClaudeSessionEnabled::Auto,
                Outcome::Direct,
            ),
            (
                ClaudeTransportSetting::Auto,
                ClaudeSessionEnabled::Off,
                Outcome::Guidance("claude.session_off", Some("claude.session_off")),
            ),
            (
                ClaudeTransportSetting::ClaudeSession,
                ClaudeSessionEnabled::Off,
                Outcome::Guidance("claude.session_off", Some("claude.session_off")),
            ),
            (
                ClaudeTransportSetting::Direct,
                ClaudeSessionEnabled::Off,
                Outcome::Direct,
            ),
            (
                ClaudeTransportSetting::ClaudeSession,
                ClaudeSessionEnabled::Auto,
                Outcome::Session("gateway", SessionProfile::UserConfig),
            ),
        ] {
            let resolution = rig
                .providers
                .claude(&environment, &settings(transport, enabled), 1);
            assert_eq!(outcome(&resolution), expected);
        }
        let both = rig.environment(
            "config",
            &[("ANTHROPIC_BASE_URL", &base), ("ANTHROPIC_API_KEY", KEY)],
        );
        assert_eq!(
            outcome(&rig.providers.claude(&both, &defaults(), 2)),
            Outcome::Direct
        );
        let first_party = rig.environment("config", &[]);
        assert_eq!(
            outcome(&rig.providers.claude(&first_party, &defaults(), 2)),
            Outcome::Direct
        );
        assert_eq!(rig.auth_runs(), 0);
    }

    #[tokio::test]
    async fn a_blocked_gateway_session_never_falls_back_to_direct() {
        let Some(rig) = Rig::new() else {
            return;
        };
        let (base, requests) = scripted_gateway(vec![]).await;
        let spawner = quip_external_config::ProcessSpawner::new(std::env::temp_dir());
        let state = rig.path("state");
        // The bearer selects the CLI immediately. A separate API key uses
        // the CLI only after this exact configuration learned a refusal.
        for variable in ["ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_API_KEY"] {
            let environment = rig.environment(
                "config",
                &[
                    ("ANTHROPIC_BASE_URL", &base),
                    (variable, KEY),
                    ("FAKE_CLAUDE_VERSION", "2.1.100"),
                ],
            );
            let mut report = report::ClaudeReport::resolve(
                environment.view(),
                &rig.path("home"),
                &defaults(),
                &spawner,
            );
            if variable == "ANTHROPIC_API_KEY" {
                let (key, host) = report.gateway_key().unwrap();
                rig.providers.gateway.remember(&key, &host);
            }
            report.set_session_state(state.join(wire::STATE_DIR));
            assert!(report.gate_session(report.cli(&spawner).as_ref()));
            assert_eq!(report.code, Some(wire::VERSION_BLOCKED));
            assert!(report.probe().await.is_none());
            let resolution = rig.providers.claude(&environment, &defaults(), 0);
            assert_eq!(
                outcome(&resolution),
                Outcome::Guidance(wire::VERSION_BLOCKED, None)
            );
        }
        assert_eq!(requests.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn automatic_gateway_selection_survives_cli_removal_and_daemon_restart() {
        let Some(rig) = Rig::new() else {
            return;
        };
        let (base, requests) = scripted_gateway(vec![]).await;
        let vars = [
            ("ANTHROPIC_BASE_URL", base.as_str()),
            ("ANTHROPIC_AUTH_TOKEN", KEY),
        ];
        let environment = rig.environment("config", &vars);
        let first = rig.providers.claude(&environment, &defaults(), 0);
        assert!(matches!(outcome(&first), Outcome::Session("gateway", _)));
        std::fs::remove_file(rig.path("bin/claude")).unwrap();
        let state = rig.path("state");
        let providers = ExternalProviders::with_state_and_scratch(&state, rig.path("scratch"));
        let spawner = quip_external_config::ProcessSpawner::new(std::env::temp_dir());
        let mut report = report::ClaudeReport::resolve(
            environment.view(),
            &rig.path("home"),
            &defaults(),
            &spawner,
        );
        report.set_session_state(state.join(wire::STATE_DIR));
        assert_eq!(report.code, Some(guidance::CLAUDE_CLI_MISSING.code));
        assert!(report.probe().await.is_none());
        assert_eq!(
            outcome(&providers.claude(&environment, &defaults(), 0)),
            Outcome::Guidance(guidance::CLAUDE_CLI_MISSING.code, None)
        );
        // A fresh login with no route history must also stay on the CLI.
        let other = rig.environment("other-config", &vars);
        assert_eq!(
            outcome(&providers.claude(&other, &defaults(), 0)),
            Outcome::Guidance(guidance::CLAUDE_CLI_MISSING.code, None)
        );
        assert_eq!(
            outcome(&providers.claude(
                &other,
                &settings(ClaudeTransportSetting::Direct, ClaudeSessionEnabled::Auto),
                1
            )),
            Outcome::Direct
        );
        assert_eq!(requests.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn an_api_key_gateway_without_the_cli_still_honors_a_remembered_refusal() {
        let Some(rig) = Rig::new() else {
            return;
        };
        std::fs::remove_file(rig.path("bin/claude")).unwrap();
        let (base, requests) = scripted_gateway(vec![]).await;
        let vars = [
            ("ANTHROPIC_BASE_URL", base.as_str()),
            ("ANTHROPIC_API_KEY", KEY),
        ];
        let environment = rig.environment("config", &vars);
        let spawner = quip_external_config::ProcessSpawner::new(std::env::temp_dir());
        let mut report = report::ClaudeReport::resolve(
            environment.view(),
            &rig.path("home"),
            &defaults(),
            &spawner,
        );
        assert_eq!(
            outcome(&rig.providers.claude(&environment, &defaults(), 0)),
            Outcome::Direct
        );
        let (key, host) = report.gateway_key().unwrap();
        rig.providers.gateway.remember(&key, &host);
        report.set_session_state(rig.path("state/claude-session"));
        assert_eq!(report.code, Some(guidance::CLAUDE_CLI_MISSING.code));
        assert!(report.probe().await.is_none());
        let lines = gateway::claude_gateway_lines(&report, &rig.path("state"), true);
        assert_eq!(lines.len(), 1);
        assert!(rig.providers.gateway.remembered(&key).is_some());
        let blocked = rig.providers.claude(&environment, &defaults(), 0);
        assert_eq!(
            outcome(&blocked),
            Outcome::Guidance(guidance::CLAUDE_CLI_MISSING.code, None)
        );
        let other = rig.environment("other-config", &vars);
        assert_eq!(
            outcome(&rig.providers.claude(&other, &defaults(), 0)),
            Outcome::Direct
        );
        assert_eq!(requests.load(Ordering::SeqCst), 0);
    }

    /// A custom endpoint's chats keep the claude-session route for the same
    /// configuration in reserve, built only when the endpoint refuses (the
    /// gateway fallback). Two refusals in a row send the request through
    /// the session step, whose reply the turn gets with the one-time notice
    /// last; the choice is kept in Quip's state, the chat's later requests
    /// go through the session with the notice until a client has it, and
    /// the status says why. A refused session login and `quip provider
    /// check claude` take it back. With `transport = "direct"` or the
    /// session transport off there is no fallback.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_gateway_that_refuses_quip_is_remembered_and_served_through_the_session() {
        let Some(rig) = Rig::new() else {
            return;
        };
        let (gateway, requests) = scripted_gateway(Vec::new()).await;
        let (session_base, session_requests) = scripted_gateway(vec![200, 200]).await;
        *lock(&rig.providers.refusal_step) = Some(stand_in_step(&session_base));
        let environment = rig.environment(
            "config",
            &[("ANTHROPIC_BASE_URL", &gateway), ("ANTHROPIC_API_KEY", KEY)],
        );
        let routes_file = rig.path("state").join(gateway::ROUTES_FILE);
        let resolution = rig.providers.claude(&environment, &defaults(), 0);
        let (key, remembered) = fallback_of(&resolution).expect("a session in reserve");
        assert!(!remembered);
        assert_eq!(key.credential, "ANTHROPIC_API_KEY (environment)");
        assert!(!format!("{key:?}").contains(KEY));
        assert!(resolution.status().transport.is_none());
        // Nothing of the session was prepared, and `claude --version` did
        // not run.
        assert!(lock(&rig.providers.sessions.host).is_none());
        let cli_log = std::fs::read_to_string(rig.path("cli.log")).unwrap_or_default();
        assert!(!cli_log.contains("--version"), "{cli_log}");
        let session = SessionId::new();
        let direct = route(&rig.providers, &environment, session, &resolution);
        assert!(
            matches!(&direct.provider, ModelProvider::Anthropic(provider) if provider.has_fallback())
        );
        assert!(direct.notices.is_empty());

        // Neither `transport = "direct"` nor the session switched off keeps
        // one.
        for settings in [
            settings(ClaudeTransportSetting::Direct, ClaudeSessionEnabled::Auto),
            settings(ClaudeTransportSetting::Auto, ClaudeSessionEnabled::Off),
        ] {
            let resolution = rig.providers.claude(&environment, &settings, 1);
            assert_eq!(fallback_of(&resolution), None);
        }

        // Refused twice: the session step answers, the notice comes last,
        // and the route is remembered, as labels only.
        let (text, notices) = reply(&direct.provider).await;
        assert_eq!(text, "answered");
        assert_eq!(notices.last().map(String::as_str), Some(GATEWAY_NOTICE));
        assert_eq!(requests.load(Ordering::SeqCst), 2);
        assert_eq!(session_requests.load(Ordering::SeqCst), 1);
        let text = std::fs::read_to_string(&routes_file).unwrap();
        assert!(!text.contains(KEY), "{text}");
        assert!(text.contains("127.0.0.1"), "{text}");

        let resolution = rig.providers.claude(&environment, &defaults(), 0);
        assert_eq!(fallback_of(&resolution), Some((key.clone(), true)));
        let transport = resolution.status().transport.unwrap();
        assert_eq!(transport.kind, GATEWAY_REFUSED);
        assert_eq!(
            transport.login,
            "claude CLI session (gateway refuses direct requests)"
        );
        let first = route(&rig.providers, &environment, session, &resolution);
        assert!(matches!(first.provider, ModelProvider::ClaudeSession(_)));
        // The turn that fell back showed the notice, but no client has had
        // it yet: the next route carries it once.
        assert_eq!(
            first.notices.last().map(String::as_str),
            Some(GATEWAY_NOTICE)
        );
        rig.providers.notices_delivered(&first.notices);
        let again = route(&rig.providers, &environment, session, &resolution);
        assert!(matches!(again.provider, ModelProvider::ClaudeSession(_)));
        assert!(again.notices.is_empty(), "{:?}", again.notices);

        // A session step refused for its login takes it back.
        rig.providers
            .sessions
            .observer(&rig.path("config"))
            .signed_out();
        let resolution = rig.providers.claude(&environment, &defaults(), 0);
        assert_eq!(fallback_of(&resolution), Some((key.clone(), false)));

        // So does `quip provider check claude`, for this configuration.
        rig.providers.gateway.remember(&key, "127.0.0.1");
        let resolution = rig.providers.claude(&environment, &defaults(), 0);
        assert_eq!(fallback_of(&resolution), Some((key.clone(), true)));
        let spawner = quip_external_config::ProcessSpawner::new(std::env::temp_dir())
            .allow_explicit_queries();
        let report = report::ClaudeReport::resolve(
            environment.view(),
            &rig.path("home"),
            &defaults(),
            &spawner,
        );
        let lines = gateway::claude_gateway_lines(&report, &rig.path("state"), false);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0]
                .detail
                .contains("go through the claude CLI session")
        );
        assert!(routes_file.exists());
        let lines = gateway::claude_gateway_lines(&report, &rig.path("state"), true);
        assert!(
            lines[0].detail.contains("this check reset that"),
            "{lines:?}"
        );
        let resolution = rig.providers.claude(&environment, &defaults(), 0);
        assert_eq!(fallback_of(&resolution), Some((key, false)));
    }

    /// A gateway that has served Quip directly is remembered across a
    /// restart: its first 503 in the new daemon is an outage, which fails
    /// for the executor to retry, never a refusal that pins the session.
    /// A refusal that the session can't serve either fails with the
    /// gateway's error and remembers nothing; and a refused request takes
    /// the session transport's own permit.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_gateway_that_served_quip_stays_direct_after_a_restart() {
        use quip_models::wire::anthropic::RefusalFallback;
        let Some(rig) = Rig::new() else {
            return;
        };
        let (gateway, requests) = scripted_gateway(vec![200, 503, 200]).await;
        let environment = rig.environment(
            "config",
            &[("ANTHROPIC_BASE_URL", &gateway), ("ANTHROPIC_API_KEY", KEY)],
        );
        let routes_file = rig.path("state").join(gateway::ROUTES_FILE);
        let session = SessionId::new();
        let resolution = rig.providers.claude(&environment, &defaults(), 0);
        let direct = route(&rig.providers, &environment, session, &resolution);
        assert_eq!(reply(&direct.provider).await.0, "answered");
        assert!(
            std::fs::read_to_string(&routes_file)
                .unwrap()
                .contains("served")
        );

        // A new daemon over the same state.
        let restarted = Arc::new(ExternalProviders::with_state_and_scratch(
            &rig.path("state"),
            rig.path("restarted-scratch"),
        ));
        let resolution = restarted.claude(&environment, &defaults(), 0);
        let direct = route(&restarted, &environment, session, &resolution);
        let error = direct.provider.stream(hello()).await.unwrap_err();
        assert_eq!(
            error.transient,
            Some(quip_models::TransientCause::ServerError),
            "{error:?}"
        );
        assert_eq!(requests.load(Ordering::SeqCst), 2);
        let resolution = restarted.claude(&environment, &defaults(), 0);
        assert_eq!(
            fallback_of(&resolution).map(|(_, remembered)| remembered),
            Some(false)
        );
        // The executor's retry finds the gateway back.
        assert_eq!(reply(&direct.provider).await.0, "answered");
        assert_eq!(requests.load(Ordering::SeqCst), 3);

        // A gateway that never served Quip and refuses, where the fake
        // `claude` can't run the session step: the gateway's own 503, and
        // nothing remembered.
        let (refusing, _) = scripted_gateway(Vec::new()).await;
        let environment = rig.environment(
            "other-config",
            &[
                ("ANTHROPIC_BASE_URL", &refusing),
                ("ANTHROPIC_API_KEY", KEY),
            ],
        );
        let resolution = rig.providers.claude(&environment, &defaults(), 0);
        let direct = route(&rig.providers, &environment, session, &resolution);
        let error = direct.provider.stream(hello()).await.unwrap_err();
        assert_eq!(
            error.transient,
            Some(quip_models::TransientCause::ServerError),
            "{error:?}"
        );
        let (key, _) = fallback_of(&resolution).unwrap();
        assert!(rig.providers.gateway.remembered(&key).is_none());

        // The refused request's step takes the transport's permit, not the
        // direct path's.
        let refused = super::super::RefusedGateway {
            providers: Arc::clone(&rig.providers),
            resolution: Arc::clone(&resolution),
            session,
            model: resolution.models()[0].row.id.clone(),
            preferences: ChatModelPreferences::default(),
            state: rig.providers.chat_state(&environment, session),
        };
        let fallback = refused.refused("127.0.0.1").unwrap();
        let expected = rig.providers.sessions.permit(
            resolution.settings.session.max_concurrent,
            LoginKind::Direct,
        );
        assert!(Arc::ptr_eq(fallback.permit.as_ref().unwrap(), &expected));
        assert!(!refused.served_before());
    }
}
