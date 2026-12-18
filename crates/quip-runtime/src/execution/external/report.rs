//! Claude as the user's Claude Code configuration gives it to Quip,
//! resolved in this process with its own environment and working directory
//! (EP §6.8, §8.1, §8.2): `quip provider`, `quip doctor` and the CLI's model
//! flags. A chat started here captures this environment, so its daemon
//! resolves the same rows; `--session` asks the daemon instead.
//!
//! Only labels leave a report. The credential values stay inside the
//! provider it keeps for the reachability check and in the loaded
//! configuration the explicit `claude auth status` check scrubs with.

use super::{ClaudeModel, claude_model, claude_session, credential_slots};
use crate::settings::{ClaudeProviderSettings, ProviderEnabled, ProvidersSettings};
use quip_external_config::{
    EnvView, Notice, Platform, RealFs, Spawner,
    claude::{
        self as claude_config,
        auth_status::{self, AuthStatus, LoginState},
        credentials::{self, ClaudeConfig, CredentialKind, Verdict},
        models::{self, ModelSource},
        settings,
        transport::{self as claude_transport, LoginKind, SessionPlan, TransportChoice},
    },
    command::CredentialCache,
    guidance::{
        CLAUDE_CLI_MISSING, CLAUDE_NO_USABLE_CREDENTIAL, CLAUDE_SESSION_OFF,
        CLAUDE_SUBSCRIPTION_GATEWAY,
    },
    spawn::{claude_version, find_program},
};
use quip_models::external::http::HttpPlan;
use quip_models::wire::anthropic::{AnthropicProvider, AnthropicSettings, Reachability};
use quip_types::{Billing, ChatModel, CredentialSlot, ProviderState};
use std::path::{Path, PathBuf};

/// The Claude Code version Quip was tested with (EP §4.7).
pub const TESTED_CLAUDE_VERSION: &str = models::TESTED_CLAUDE_VERSION;
/// Older versions get a notice (EP §4.7, an assumption).
pub const MIN_CLAUDE_VERSION: &str = "2.1.0";

/// What the resolver decided, before `[providers.claude] enabled` applies.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaudeVerdict {
    Ready,
    NotConfigured,
    Unsupported,
    Refused,
}

/// Where the endpoint is and which variable chose it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EndpointLabel {
    /// `scheme://host[:port]/path`, without userinfo, query or fragment.
    pub url: String,
    pub host: String,
    /// `ANTHROPIC_BASE_URL` and its layer, or `None` for the default.
    pub source: Option<(String, String)>,
}

/// One model a ready endpoint lists, with the limits `quip provider show`
/// prints besides the chat row's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReportedModel {
    pub row: ChatModel,
    /// The provider's own output maximum, before Quip's limits.
    pub max_output_tokens: u64,
    /// Where a chat at the default ceiling compacts.
    pub compaction_trigger: Option<u64>,
}

/// What `claude auth status --json` said, next to Quip's own answer (EP
/// §4.7).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoginCheck {
    /// It agrees with the credential Quip uses.
    Agrees(String),
    /// It names another credential kind; both labels.
    Differs { reported: String, quip: String },
    /// It refined Quip's `claude.no_usable_credential` into this code.
    Refined(&'static str),
    /// It said something that neither agrees nor refines.
    Reported(String),
    /// It named no claude.ai login, so the Anthropic profile on disk is the
    /// one Claude Code uses (EP §4.2.4 step 3): the answer's label and the
    /// profile's.
    UsesProfile { reported: String, profile: String },
    /// It named a login the Claude-session transport serves (CT §3.1): the
    /// answer's label.
    Session(String),
    /// `claude` is not on `PATH`.
    NoCli,
    /// The command failed; the text is scrubbed and cut.
    Failed(String),
}

/// The installed `claude`, when one is on `PATH`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaudeCli {
    pub path: PathBuf,
    /// `None` when `claude --version` failed.
    pub version: Option<String>,
}

impl ClaudeCli {
    /// A notice when the version is newer than the tested one or older than
    /// the oldest one Quip expects.
    pub fn drift(&self) -> Option<String> {
        let version = self.version.as_deref()?;
        if compare_versions(version, TESTED_CLAUDE_VERSION).is_gt() {
            Some(format!(
                "{version} is newer than the tested {TESTED_CLAUDE_VERSION}"
            ))
        } else if compare_versions(version, MIN_CLAUDE_VERSION).is_lt() {
            Some(format!(
                "{version} is older than {MIN_CLAUDE_VERSION}, the oldest version Quip expects"
            ))
        } else {
            None
        }
    }
}

/// Dotted numeric comparison; a part that is not a number compares as 0.
pub(super) fn compare_versions(a: &str, b: &str) -> std::cmp::Ordering {
    let parts = |text: &str| -> Vec<u64> {
        text.split(['.', '-', '+'])
            .take(3)
            .map(|part| part.parse().unwrap_or(0))
            .collect()
    };
    parts(a).cmp(&parts(b))
}

/// The Claude-session transport as the transport rule chose it for a
/// report (CT §3): labels only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionReport {
    pub choice: TransportChoice,
    pub kind: LoginKind,
    /// The `claude` binary the transport runs, when the rule chose it.
    pub program: Option<PathBuf>,
    /// The one-time notice's text, for the kinds that get it (CT §3.3),
    /// which `quip provider show` and doctor repeat.
    pub notice: Option<String>,
}

impl SessionReport {
    /// How the session runs, when the rule chose the transport.
    pub fn plan(&self) -> Option<SessionPlan> {
        match self.choice {
            TransportChoice::Session(plan) => Some(plan),
            _ => None,
        }
    }

    /// Whether the transport serves the login: chosen, with `claude` found.
    pub fn serves(&self) -> bool {
        self.plan().is_some() && self.program.is_some()
    }
}

/// Claude for this process's environment and a working directory.
pub struct ClaudeReport {
    pub enabled: ProviderEnabled,
    pub verdict: ClaudeVerdict,
    /// The reason code when not ready.
    pub code: Option<&'static str>,
    /// The guidance for `code` (EP §4.5).
    pub guidance: Option<String>,
    /// Claude Code's config directory, as a label, when there is one.
    pub config_dir: Option<String>,
    pub endpoint: Option<EndpointLabel>,
    pub credentials: Vec<CredentialSlot>,
    /// Custom header names, never values.
    pub headers: Vec<String>,
    pub billing: Option<Billing>,
    /// The default model's internal id and where it was chosen.
    pub default_model: Option<(String, String)>,
    pub models: Vec<ReportedModel>,
    pub notices: Vec<Notice>,
    kind: Option<CredentialKind>,
    /// Whether `apiKeyHelper` fills a slot.
    helper: bool,
    aliases: Vec<(String, String)>,
    provider: Option<AnthropicProvider>,
    config: Option<ClaudeConfig>,
    env: EnvView,
    /// What settling a profile on disk found, which [`Self::check_login`]
    /// gives instead of asking again.
    settled: Option<LoginCheck>,
    /// The last answer of `claude auth status --json`, as labels.
    login: Option<AuthStatus>,
    /// The Claude-session transport, as the rule chose it; `None` when the
    /// rule didn't run, as with Claude off or no config dir.
    pub session: Option<SessionReport>,
    /// The `[providers.claude]` settings it resolved under.
    settings: ClaudeProviderSettings,
    /// The first credential, endpoint or transport variable from the env
    /// block of user settings, which the rule reads.
    user_settings: Option<&'static str>,
    /// `$QUIP_STATE/claude-session`, for the doctor's calibration and
    /// leftover lines.
    session_state: Option<PathBuf>,
    /// [`Self::gate_session`] found the login the transport serves blocked.
    blocked: bool,
}

impl ClaudeReport {
    /// Resolves Claude for `env` and `cwd` under `settings`, reading files.
    /// Nothing is sent, and a credential command runs only when
    /// [`Self::probe`] sends. Only an Anthropic profile on disk runs
    /// anything: it is settled as the daemon settles it, with `claude auth
    /// status --json` through `spawner`, which must allow explicit queries,
    /// so a claude.ai login takes the profile's place (EP §4.2.4 step 3).
    pub fn resolve(
        env: EnvView,
        cwd: &Path,
        settings: &ProvidersSettings,
        spawner: &dyn Spawner,
    ) -> Self {
        Self::resolve_with(env, cwd, settings, spawner, None)
    }

    /// [`Self::resolve`] for the daemon's Recheck: a credential command
    /// runs through the daemon's `commands`, so the probe sends the value
    /// the chat's next request sends, and a fresh one is not run again.
    pub(crate) fn resolve_sharing(
        env: EnvView,
        cwd: &Path,
        settings: &ProvidersSettings,
        spawner: &dyn Spawner,
        commands: &CredentialCache,
    ) -> Self {
        Self::resolve_with(env, cwd, settings, spawner, Some(commands))
    }

    fn resolve_with(
        env: EnvView,
        cwd: &Path,
        settings: &ProvidersSettings,
        spawner: &dyn Spawner,
        commands: Option<&CredentialCache>,
    ) -> Self {
        let settings = &settings.claude;
        let mut report = Self {
            enabled: settings.enabled,
            verdict: ClaudeVerdict::NotConfigured,
            code: None,
            guidance: None,
            config_dir: None,
            endpoint: None,
            credentials: Vec::new(),
            headers: Vec::new(),
            billing: None,
            default_model: None,
            models: Vec::new(),
            notices: Vec::new(),
            kind: None,
            helper: false,
            aliases: Vec::new(),
            provider: None,
            config: None,
            env,
            settled: None,
            login: None,
            session: None,
            settings: settings.clone(),
            user_settings: None,
            session_state: None,
            blocked: false,
        };
        let Ok(dir) = claude_config::config_dir(&report.env) else {
            report.code = Some("claude.no_home");
            report.guidance =
                Some("Quip found no HOME or CLAUDE_CONFIG_DIR in this environment.".into());
            return report;
        };
        report.config_dir = Some(
            quip_external_config::label(&dir.path, &report.env)
                .as_str()
                .to_owned(),
        );
        let config = ClaudeConfig::load(&RealFs, &dir.path, Platform::current(), &report.env);
        report
            .notices
            .extend(config.settings.errors.iter().map(|error| Notice {
                code: "claude.settings_error",
                text: error.to_string(),
            }));
        report.notices.extend(settings::hints(
            &RealFs,
            &config.settings,
            Platform::current(),
            &report.env,
        ));
        // In HOME, the project's `.claude` is the user settings directory.
        let project = cwd.join(".claude");
        let same = |a: &Path, b: &Path| {
            a.canonicalize()
                .is_ok_and(|a| b.canonicalize().is_ok_and(|b| a == b))
        };
        if !same(&project, &dir.path) {
            report
                .notices
                .extend(settings::project_notice(&RealFs, cwd, &report.env));
        }
        let mut resolved = credentials::resolve(&config, &report.env, &RealFs);
        if resolved.profile_pending() {
            let label = resolved
                .profile
                .as_ref()
                .map(|profile| profile.label().to_owned())
                .unwrap_or_default();
            let dir = report.config_dir.clone().unwrap_or_default();
            let outcome = if find_program("claude", &report.env).is_some() {
                auth_status::check(spawner, &report.env, &config.scrubber(&report.env))
            } else {
                Err(auth_status::AuthStatusError::Spawn(
                    quip_external_config::SpawnError::NotFound,
                ))
            };
            resolved = resolved.settle_profile(&outcome, &dir);
            report.login = outcome.as_ref().ok().cloned();
            report.settled = Some(match outcome {
                Ok(status) => match status.login() {
                    LoginState::Subscription | LoginState::KeychainKey => {
                        LoginCheck::Refined(resolved.verdict.code().unwrap_or_default())
                    }
                    LoginState::SignedOut | LoginState::Other => LoginCheck::UsesProfile {
                        reported: status.label(),
                        profile: label,
                    },
                },
                Err(auth_status::AuthStatusError::Spawn(
                    quip_external_config::SpawnError::NotFound,
                )) => LoginCheck::NoCli,
                Err(error) => LoginCheck::Failed(error.to_string()),
            });
        }
        // The transport rule (CT §3.1), as the daemon applies it:
        // `no_usable_credential` is refined with Claude Code's answer unless
        // the transport couldn't serve it. The daemon never resolves a
        // provider that is off, so the rule doesn't run and nothing is asked.
        report.user_settings = resolved.session_user_settings();
        let policy = claude_session::policy(settings);
        let mut kind = super::gateway::login_kind(&resolved, &policy);
        let off = settings.enabled == ProviderEnabled::Off;
        let mut choice = if off {
            TransportChoice::Guidance { hint: None }
        } else {
            claude_transport::choose(kind, &policy, report.user_settings)
        };
        if choice == TransportChoice::Refine {
            choice = TransportChoice::Guidance { hint: None };
            let dir = report.config_dir.clone().unwrap_or_default();
            let outcome = if find_program("claude", &report.env).is_some() {
                auth_status::check(spawner, &report.env, &config.scrubber(&report.env))
            } else {
                Err(auth_status::AuthStatusError::Spawn(
                    quip_external_config::SpawnError::NotFound,
                ))
            };
            report.settled = Some(match outcome {
                Ok(status) => {
                    kind = LoginKind::refined(status.login());
                    resolved = resolved.refine(&status, &dir);
                    choice = claude_transport::choose(kind, &policy, report.user_settings);
                    let settled = match (choice, resolved.verdict.code()) {
                        (TransportChoice::Session(_), _) => LoginCheck::Session(status.label()),
                        (_, Some(code)) if code != CLAUDE_NO_USABLE_CREDENTIAL.code => {
                            LoginCheck::Refined(code)
                        }
                        _ => LoginCheck::Reported(status.label()),
                    };
                    report.login = Some(status);
                    settled
                }
                Err(auth_status::AuthStatusError::Spawn(
                    quip_external_config::SpawnError::NotFound,
                )) => LoginCheck::NoCli,
                Err(error) => LoginCheck::Failed(error.to_string()),
            });
        }
        // A profile's check that found a login the transport serves says so.
        if let (TransportChoice::Session(_), Some(LoginCheck::Refined(_)), Some(status)) =
            (choice, &report.settled, &report.login)
        {
            report.settled = Some(LoginCheck::Session(status.label()));
        }
        if !off {
            report.session = Some(SessionReport {
                choice,
                kind,
                program: None,
                notice: None,
            });
        }
        report.notices.extend(resolved.notices);
        if let TransportChoice::Session(_) = choice {
            report.session_route(config, settings, kind, resolved.verdict);
            return report;
        }
        let hint = match choice {
            TransportChoice::Guidance { hint } => hint,
            _ => None,
        };
        // A disabled session is never permission to send the credential
        // directly, including during an explicit check of a disabled provider.
        if kind == LoginKind::Gateway {
            if let Verdict::Ready(endpoint) = &resolved.verdict {
                report.endpoint_labels(endpoint);
            }
            report.gateway_disabled();
            report.config = Some(config);
            return report;
        }
        let endpoint = match resolved.verdict {
            Verdict::Ready(endpoint) => endpoint,
            Verdict::NotConfigured(reason) => {
                report.reason(ClaudeVerdict::NotConfigured, reason);
                report.hint(hint);
                report.config = Some(config);
                return report;
            }
            Verdict::Unsupported(reason) => {
                report.reason(ClaudeVerdict::Unsupported, reason);
                report.hint(hint);
                report.config = Some(config);
                return report;
            }
            Verdict::Refused(reason) => {
                report.reason(ClaudeVerdict::Refused, reason);
                report.hint(hint);
                report.config = Some(config);
                return report;
            }
        };
        report.verdict = ClaudeVerdict::Ready;
        let billing = report.endpoint_labels(&endpoint);
        report.billing = Some(billing);
        let host = endpoint.base_url.host.clone();
        let listed = report.list_models(&config, settings, billing, &host);
        if let Some(first) = listed.first() {
            let base =
                AnthropicSettings::new(first.external().wire_model.clone(), first.traits.clone());
            let credentials::ClaudeEndpoint {
                base_url,
                mut auth,
                headers,
                betas,
                transport,
                ..
            } = *endpoint;
            if let Some(commands) = commands {
                auth.share(commands);
            }
            // A credential command runs before the probe's deadline starts,
            // so one that takes long says so on stderr instead of leaving the
            // check silent (EP §4.2.5).
            let plan = HttpPlan::claude(base_url, auth, headers, transport)
                .with_wait_notice(super::command_wait_notice());
            match AnthropicProvider::from_plan(plan, betas, base) {
                Ok(provider) => report.provider = Some(provider),
                Err(error) => {
                    report.verdict = ClaudeVerdict::Unsupported;
                    report.code = Some("claude.client");
                    report.guidance = Some(format!(
                        "Quip could not prepare the Claude client ({:?}).",
                        error.kind
                    ));
                }
            }
        } else {
            report.verdict = ClaudeVerdict::Unsupported;
            report.code = Some("claude.no_models");
            report.guidance =
                Some("Claude Code's availableModels allows no model Quip can list.".into());
        }
        report.config = Some(config);
        report
    }

    fn reason(&mut self, verdict: ClaudeVerdict, reason: credentials::Reason) {
        self.verdict = verdict;
        self.code = Some(reason.code);
        self.guidance = Some(reason.text);
    }

    /// The hint's sentence after the guidance (CT §3.2).
    fn hint(&mut self, hint: Option<claude_transport::SessionHint>) {
        if let (Some(hint), Some(guidance)) = (hint, self.guidance.as_mut()) {
            guidance.push(' ');
            guidance.push_str(hint.guidance().text);
        }
    }

    /// Fills the endpoint, credential and header labels of a ready
    /// endpoint; returns its billing.
    fn endpoint_labels(&mut self, endpoint: &credentials::ClaudeEndpoint) -> Billing {
        self.kind = endpoint.auth.kind();
        self.helper = [&endpoint.auth.bearer, &endpoint.auth.api_key]
            .into_iter()
            .flatten()
            .any(|slot| slot.origin.variable == credentials::HELPER_ORIGIN);
        self.credentials = credential_slots(endpoint);
        self.headers = endpoint
            .headers
            .iter()
            .map(|header| header.name.clone())
            .collect();
        self.endpoint = Some(EndpointLabel {
            url: endpoint.base_url.as_string(),
            host: endpoint.base_url.host.clone(),
            source: endpoint
                .base_url_origin
                .map(|origin| (origin.variable.to_owned(), origin.layer_label().to_owned())),
        });
        match endpoint.billing {
            credentials::Billing::Metered => Billing::Metered,
            credentials::Billing::Unknown => Billing::Unknown,
        }
    }

    /// Lists the models, the default and the aliases with `endpoint` as
    /// their endpoint label.
    fn list_models(
        &mut self,
        config: &ClaudeConfig,
        settings: &ClaudeProviderSettings,
        billing: Billing,
        endpoint: &str,
    ) -> Vec<ClaudeModel> {
        let listing = models::fallback_listing(&config.env, &config.settings, &settings.models);
        let default_source = listing.first().map(|model| source_label(&model.source));
        let listed: Vec<ClaudeModel> = listing
            .into_iter()
            .map(|model| claude_model(config, model, settings, billing, endpoint))
            .collect();
        self.default_model = listed
            .first()
            .zip(default_source)
            .map(|(model, source)| (model.row.id.clone(), source));
        self.aliases = super::claude_aliases(config, &listed);
        self.models = listed
            .iter()
            .map(|model| ReportedModel {
                row: model.row.clone(),
                max_output_tokens: model.traits.max_output,
                compaction_trigger: model
                    .row
                    .context
                    .as_ref()
                    .and_then(|context| model.policy(context.default))
                    .map(|policy| policy.trigger_tokens()),
            })
            .collect();
        listed
    }

    /// The report once the rule chose the transport for `kind` (CT §3.1):
    /// ready with the session's models when `claude` is on `PATH`, sending
    /// nothing itself; a forced usable credential keeps its labels.
    fn session_route(
        &mut self,
        config: ClaudeConfig,
        settings: &ClaudeProviderSettings,
        kind: LoginKind,
        verdict: Verdict,
    ) {
        let program = quip_models::wire::claude_session::find_claude(&self.env);
        let label = self.config_dir.clone().unwrap_or_default();
        if let Some(session) = self.session.as_mut() {
            session.program = program.clone();
            session.notice = claude_session::first_use_notice(kind, &label);
        }
        if program.is_none() {
            self.verdict = ClaudeVerdict::Unsupported;
            self.code = Some(CLAUDE_CLI_MISSING.code);
            self.guidance = Some(CLAUDE_CLI_MISSING.text.into());
            self.config = Some(config);
            return;
        }
        let direct = match &verdict {
            Verdict::Ready(endpoint) => self.endpoint_labels(endpoint),
            _ => Billing::Unknown,
        };
        let billing = claude_session::billing(kind, direct);
        self.verdict = ClaudeVerdict::Ready;
        self.code = None;
        self.guidance = None;
        self.billing = Some(billing);
        self.list_models(
            &config,
            settings,
            billing,
            claude_session::model_endpoint(kind, &verdict),
        );
        if self.models.is_empty() {
            self.verdict = ClaudeVerdict::Unsupported;
            self.code = Some("claude.no_models");
            self.guidance =
                Some("Claude Code's availableModels allows no model Quip can list.".into());
        }
        self.config = Some(config);
    }

    fn gateway_disabled(&mut self) {
        self.verdict = ClaudeVerdict::Unsupported;
        if self.enabled == ProviderEnabled::Off {
            self.code = Some(super::CLAUDE_OFF);
            self.guidance = Some("Claude models are off in settings.".into());
        } else {
            self.code = Some(CLAUDE_SESSION_OFF.code);
            self.guidance = Some(CLAUDE_SESSION_OFF.text.into());
        }
    }

    pub(super) fn auto_gateway(&self) -> bool {
        self.settings.transport == claude_transport::TransportSetting::Auto
    }

    pub(super) fn allows_gateway_session(&self) -> bool {
        self.auto_gateway()
            && self.enabled != ProviderEnabled::Off
            && self.settings.session.enabled != claude_transport::SessionEnabled::Off
    }

    /// Recheck must not forget a required CLI route just because the
    /// binary is now missing or its integrity check failed.
    pub(super) fn gateway_blocked(&self) -> bool {
        self.verdict != ClaudeVerdict::Ready
            && self
                .session
                .as_ref()
                .is_some_and(|session| session.kind == LoginKind::Gateway)
    }

    /// The gateway fallback's key for a ready custom endpoint, as the daemon
    /// builds it for a chat started here, with the endpoint's host; `None`
    /// for Anthropic's API or an endpoint that isn't ready.
    pub fn gateway_key(&self) -> Option<(super::gateway::RouteKey, String)> {
        let provider = self.provider.as_ref()?;
        let base = provider.base_url();
        if base.is_first_party() {
            return None;
        }
        Some((
            super::gateway::RouteKey {
                endpoint: provider.endpoint_key().as_str().to_owned(),
                credential: super::gateway::RouteKey::credential_of(&self.credentials),
                config: self.config_dir.clone().unwrap_or_default(),
            },
            base.host.clone(),
        ))
    }

    /// Why a ready custom endpoint's refusal could not go to the claude
    /// CLI session, as the daemon's gateway fallback decides it; `None`
    /// when it could, or for Anthropic's API.
    pub fn gateway_fallback_missing(&self) -> Option<&'static str> {
        self.gateway_key()?;
        let policy = claude_session::policy(&self.settings);
        if policy.transport == claude_transport::TransportSetting::Direct {
            return Some("`[providers.claude] transport = \"direct\"`");
        }
        if !matches!(
            claude_transport::choose(LoginKind::Gateway, &policy, self.user_settings),
            TransportChoice::Session(_)
        ) {
            return Some("the claude-session transport is off");
        }
        if quip_models::wire::claude_session::find_claude(&self.env).is_none() {
            return Some("`claude` is not on PATH");
        }
        None
    }

    /// Whether the Claude-session transport serves the login.
    pub fn session_serves(&self) -> bool {
        self.session.as_ref().is_some_and(SessionReport::serves)
    }

    /// Applies the Claude-session transport's standing blocks to a report
    /// whose ready login it serves (CT §12.3), as the daemon applies them to
    /// a chat: a Claude Code older than the minimum, by `cli`'s version, or
    /// a failed calibration record of the binary under
    /// [`Self::session_state`] that the version doesn't replace. Every step
    /// would be refused, so the report is unsupported with the gate's code
    /// and message, and [`Self::state`] says unavailable. Runs nothing;
    /// `cli` is [`Self::cli`]'s answer. Whether it blocked.
    pub fn gate_session(&mut self, cli: Option<&ClaudeCli>) -> bool {
        use quip_models::wire::claude_session as wire;
        if self.verdict != ClaudeVerdict::Ready {
            return false;
        }
        let Some(program) = self
            .session
            .as_ref()
            .filter(|session| session.serves())
            .and_then(|session| session.program.clone())
        else {
            return false;
        };
        let version = cli.and_then(|cli| cli.version.as_deref());
        let record = self.session_state.as_ref().and_then(|state| {
            wire::BinaryIdentity::of(&program)
                .ok()
                .and_then(|identity| {
                    wire::CalibrationStore::new(state)
                        .load(&identity.hash, env!("CARGO_PKG_VERSION"))
                })
        });
        let Some((code, text)) = wire::standing_block(record.as_ref(), version) else {
            return false;
        };
        self.verdict = ClaudeVerdict::Unsupported;
        self.code = Some(code);
        self.guidance = Some(text);
        self.blocked = true;
        true
    }

    /// Whether [`Self::gate_session`] found the login it serves blocked.
    pub fn session_blocked(&self) -> bool {
        self.blocked
    }

    /// With state available the report can also honor a remembered route,
    /// including its gate and any missing CLI, before a reachability probe.
    pub fn set_session_state(&mut self, state: PathBuf) {
        if self.verdict == ClaudeVerdict::Ready
            && let Some(root) = state.parent()
            && super::gateway::claude_gateway_route(self, root).is_some()
        {
            let choice = claude_transport::choose(
                LoginKind::Gateway,
                &claude_session::policy(&self.settings),
                self.user_settings,
            );
            if !self.allows_gateway_session() {
                self.gateway_disabled();
            } else if let TransportChoice::Session(_) = choice {
                let program = quip_models::wire::claude_session::find_claude(&self.env);
                if program.is_none() {
                    self.verdict = ClaudeVerdict::Unsupported;
                    self.code = Some(CLAUDE_CLI_MISSING.code);
                    self.guidance = Some(CLAUDE_CLI_MISSING.text.into());
                }
                self.session = Some(SessionReport {
                    choice,
                    kind: LoginKind::Gateway,
                    program,
                    notice: None,
                });
            }
        }
        self.session_state = Some(state);
    }

    /// `$QUIP_STATE/claude-session`, when the caller named it.
    pub fn session_state(&self) -> Option<&Path> {
        self.session_state.as_deref()
    }

    /// The configuration it loaded, when there is one.
    pub(crate) fn config(&self) -> Option<&ClaudeConfig> {
        self.config.as_ref()
    }

    /// The environment it resolved with.
    pub(crate) fn env(&self) -> &EnvView {
        &self.env
    }

    /// What a chat started here sees, as the daemon decides it: `off`, and
    /// `auto` with nothing configured, hide Claude.
    pub fn state(&self) -> ProviderState {
        match (self.enabled, self.verdict) {
            (ProviderEnabled::Off, _) => ProviderState::Disabled,
            (_, ClaudeVerdict::Ready) => ProviderState::Ready,
            (ProviderEnabled::Auto, ClaudeVerdict::NotConfigured) => ProviderState::Disabled,
            _ => ProviderState::Unavailable,
        }
    }

    /// The rows a chat started here lists: none unless Claude is ready.
    pub fn listed_rows(&self) -> Vec<ChatModel> {
        if self.state() != ProviderState::Ready {
            return Vec::new();
        }
        self.models.iter().map(|model| model.row.clone()).collect()
    }

    /// The internal id a Claude alias (`opus`, `sonnet`, `haiku`, `fable`,
    /// `default`, `opusplan`) resolves to among the listed rows, as Claude
    /// Code resolves it; `None` for any other text.
    pub fn alias(&self, text: &str) -> Option<&str> {
        let text = text.to_ascii_lowercase();
        self.aliases
            .iter()
            .find(|(alias, _)| *alias == text)
            .map(|(_, id)| id.as_str())
    }

    /// The `claude` binary on this environment's `PATH`, and its version
    /// from `claude --version`, which runs with a fresh, empty config
    /// directory (EP §4.1.4).
    pub fn cli(&self, spawner: &dyn Spawner) -> Option<ClaudeCli> {
        let path = find_program("claude", &self.env)?;
        Some(ClaudeCli {
            path,
            version: claude_version(spawner, &self.env),
        })
    }

    /// Runs the explicit `claude auth status --json` cross-check (EP §4.7)
    /// through `spawner`, which must allow explicit queries. A
    /// `claude.no_usable_credential` verdict is refined by the answer. When
    /// [`Self::resolve`] already asked about a profile on disk, that answer
    /// is given again without running anything.
    pub fn check_login(&mut self, spawner: &dyn Spawner) -> LoginCheck {
        if let Some(settled) = &self.settled {
            return settled.clone();
        }
        let Some(config) = &self.config else {
            return LoginCheck::Failed("Claude Code's configuration could not be read".into());
        };
        if find_program("claude", &self.env).is_none() {
            return LoginCheck::NoCli;
        }
        let scrubber = config.scrubber(&self.env);
        let status = match auth_status::check(spawner, &self.env, &scrubber) {
            Ok(status) => status,
            Err(error) => return LoginCheck::Failed(error.to_string()),
        };
        self.login = Some(status.clone());
        if self.code == Some(CLAUDE_NO_USABLE_CREDENTIAL.code) {
            let dir = self.config_dir.clone().unwrap_or_default();
            let guidance = self.guidance.clone().unwrap_or_default();
            return match narrowed(&guidance, &status, &dir) {
                Some((verdict, reason)) => {
                    let code = reason.code;
                    self.reason(verdict, reason);
                    // The rule again for the refined kind: with the
                    // transport off or direct it gives guidance, perhaps
                    // with a hint (CT §3.2).
                    let kind = LoginKind::refined(status.login());
                    let choice = claude_transport::choose(
                        kind,
                        &claude_session::policy(&self.settings),
                        self.user_settings,
                    );
                    if let TransportChoice::Guidance { hint } = choice {
                        self.hint(hint);
                    }
                    if let Some(session) = self.session.as_mut() {
                        session.kind = kind;
                        session.choice = choice;
                    }
                    LoginCheck::Refined(code)
                }
                None => LoginCheck::Reported(status.label()),
            };
        }
        match self.kind {
            Some(kind) if agrees(kind, self.helper, &status) => LoginCheck::Agrees(status.label()),
            Some(_) => LoginCheck::Differs {
                reported: status.label(),
                quip: self
                    .credentials
                    .iter()
                    .map(CredentialSlot::label)
                    .collect::<Vec<_>>()
                    .join(" and "),
            },
            None => LoginCheck::Reported(status.label()),
        }
    }

    /// The last answer `claude auth status --json` gave this report, from
    /// [`Self::check_login`] or from settling a profile on disk: labels
    /// only.
    pub(crate) fn login(&self) -> Option<&AuthStatus> {
        self.login.as_ref()
    }

    /// Whether a ready endpoint answers and accepts the credential, with
    /// one free `GET /v1/models?limit=1` (EP §8.1). `None` when there is no
    /// endpoint to ask.
    ///
    /// A non-first-party answer with subscription rate-limit headers adds the
    /// `claude.subscription_gateway` notice (EP §4.1.7, §19 D1: a notice,
    /// not a refusal).
    pub async fn probe(&mut self) -> Option<Result<Reachability, String>> {
        // A remembered route retains its provider to identify the route
        // for Recheck. It must never send a direct metadata request.
        if self.verdict != ClaudeVerdict::Ready
            || self
                .session
                .as_ref()
                .and_then(SessionReport::plan)
                .is_some()
        {
            return None;
        }
        let provider = self.provider.as_ref()?;
        let result = provider.probe().await.map_err(|error| error.message);
        if provider.memory().take_subscription_notice() {
            let host = self
                .endpoint
                .as_ref()
                .map_or("the endpoint", |endpoint| endpoint.host.as_str());
            let notice = Notice {
                code: CLAUDE_SUBSCRIPTION_GATEWAY.code,
                text: CLAUDE_SUBSCRIPTION_GATEWAY.render(&[("host", host)]),
            };
            self.notices.push(notice);
        }
        Some(result)
    }
}

/// What Claude Code's `claude auth status --json` answer narrows Quip's
/// `claude.no_usable_credential` (with its `guidance`) into: the narrower
/// verdict and reason, or `None` when it narrows nothing (EP §4.7).
/// `quip provider check` narrows its report with it, and the daemon a
/// chat's resolution with the answer the chat's last `/login` Recheck got
/// (EP §6.5). `config_dir` is the label of Claude Code's config dir.
pub(crate) fn narrowed(
    guidance: &str,
    status: &AuthStatus,
    config_dir: &str,
) -> Option<(ClaudeVerdict, credentials::Reason)> {
    let refined = credentials::ClaudeCredentials {
        verdict: Verdict::NotConfigured(credentials::Reason {
            code: CLAUDE_NO_USABLE_CREDENTIAL.code,
            text: guidance.to_owned(),
        }),
        notices: Vec::new(),
        user_settings: Vec::new(),
        profile: None,
    }
    .refine(status, config_dir);
    match refined.verdict {
        Verdict::Unsupported(reason) => Some((ClaudeVerdict::Unsupported, reason)),
        Verdict::NotConfigured(reason) if reason.code != CLAUDE_NO_USABLE_CREDENTIAL.code => {
            Some((ClaudeVerdict::NotConfigured, reason))
        }
        _ => None,
    }
}

/// Claude Code's answer agrees when it names the same credential: an API
/// key as `apiKeySource ANTHROPIC_API_KEY`, a Bearer token as `authMethod
/// oauth_token`, both as both, and a slot `apiKeyHelper` fills as
/// `authMethod api_key_helper`.
fn agrees(kind: CredentialKind, helper: bool, status: &AuthStatus) -> bool {
    let key = status.api_key_source.as_deref() == Some("ANTHROPIC_API_KEY");
    let token = status.auth_method == "oauth_token";
    if helper {
        return status.logged_in && status.auth_method == "api_key_helper";
    }
    status.logged_in
        && match kind {
            CredentialKind::ApiKey => key && status.auth_method == "api_key",
            CredentialKind::AuthToken => token,
            CredentialKind::Both => token && key,
        }
}

fn source_label(source: &ModelSource) -> String {
    match source {
        ModelSource::Requested => "requested".into(),
        ModelSource::AnthropicModel(layer) => format!("ANTHROPIC_MODEL, {}", layer.layer_label()),
        ModelSource::Setting(layer) => format!("model key, {}", layer.label()),
        ModelSource::AnthropicDefaultModel(layer) => {
            format!("ANTHROPIC_DEFAULT_MODEL, {}", layer.layer_label())
        }
        ModelSource::Default => "Claude Code's default".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::ClaudeProviderSettings;

    const TOKEN: &str = "sentinel-report-token-not-a-secret";
    const PASSWORD: &str = "sentinel-report-password";
    const OAUTH_SHAPED: &str = "sk-ant-oat01-sentinel-report-not-a-secret";

    fn providers(enabled: ProviderEnabled) -> ProvidersSettings {
        ProvidersSettings {
            claude: ClaudeProviderSettings {
                enabled,
                ..ClaudeProviderSettings::default()
            },
            ..ProvidersSettings::default()
        }
    }

    fn resolve(home: &Path, vars: &[(&str, &str)], enabled: ProviderEnabled) -> ClaudeReport {
        let home_text = home.to_str().unwrap();
        let env = EnvView::from_vars(
            [("HOME", home_text), ("PATH", "/nonexistent")]
                .into_iter()
                .chain(vars.iter().copied()),
        );
        let spawner = quip_external_config::ProcessSpawner::new(std::env::temp_dir());
        let mut direct = providers(enabled);
        direct.claude.transport = claude_transport::TransportSetting::Direct;
        ClaudeReport::resolve(env, home, &direct, &spawner)
    }

    /// Every label a report gives, for the no-secret assertion.
    fn labels(report: &ClaudeReport) -> String {
        format!(
            "{:?} {:?} {:?} {:?} {:?} {:?} {:?} {:?} {:?} {:?} {:?}",
            report.verdict,
            report.code,
            report.guidance,
            report.config_dir,
            report.endpoint,
            report.credentials,
            report.headers,
            report.default_model,
            report.models,
            report.notices,
            report.aliases,
        )
    }

    #[test]
    fn a_ready_report_names_its_endpoint_and_credential_by_label_only() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".claude")).unwrap();
        std::fs::write(
            home.path().join(".claude/settings.json"),
            serde_json::json!({
                "env": {
                    "ANTHROPIC_AUTH_TOKEN": TOKEN,
                    "ANTHROPIC_CUSTOM_HEADERS": format!("X-Team: {PASSWORD}"),
                },
                "model": "sonnet",
            })
            .to_string(),
        )
        .unwrap();
        let base =
            format!("https://user:{PASSWORD}@llm-gateway.example.com/anthropic?key={PASSWORD}");
        let report = resolve(
            home.path(),
            &[("ANTHROPIC_BASE_URL", &base)],
            ProviderEnabled::Auto,
        );
        assert_eq!(
            report.verdict,
            ClaudeVerdict::Ready,
            "{:?}",
            report.guidance
        );
        assert_eq!(report.state(), ProviderState::Ready);
        assert_eq!(report.config_dir.as_deref(), Some("~/.claude"));
        assert_eq!(
            report.endpoint,
            Some(EndpointLabel {
                url: "https://llm-gateway.example.com/anthropic".into(),
                host: "llm-gateway.example.com".into(),
                source: Some(("ANTHROPIC_BASE_URL".into(), "environment".into())),
            })
        );
        assert_eq!(
            report.credentials,
            [CredentialSlot {
                header: "authorization".into(),
                source: "ANTHROPIC_AUTH_TOKEN".into(),
                layer: "user settings env".into(),
            }]
        );
        assert_eq!(report.headers, ["x-team"]);
        assert_eq!(report.billing, Some(Billing::Unknown));
        assert_eq!(
            report.default_model,
            Some((
                "claude/claude-sonnet-5-5".into(),
                "model key, user settings".into()
            ))
        );
        let ids: Vec<&str> = report
            .models
            .iter()
            .map(|model| model.row.id.as_str())
            .collect();
        assert_eq!(ids[0], "claude/claude-sonnet-5-5");
        assert!(ids.contains(&"claude/claude-opus-5-5"), "{ids:?}");
        assert_eq!(report.alias("Opus"), Some("claude/claude-opus-5-5"));
        assert_eq!(report.alias("default"), Some("claude/claude-opus-5-5"));
        assert_eq!(report.alias("sonnet"), Some("claude/claude-sonnet-5-5"));
        assert_eq!(report.alias("claude-sonnet-5-5"), None);
        let opus = report
            .models
            .iter()
            .find(|model| model.row.id == "claude/claude-opus-5-5")
            .unwrap();
        let context = opus.row.context.as_ref().unwrap();
        assert_eq!(context.default, 400_000);
        assert_eq!(opus.compaction_trigger, Some(400_000 - 33_000));
        assert!(opus.max_output_tokens >= u64::from(opus.row.output_tokens));
        assert_eq!(report.listed_rows().len(), report.models.len());

        let text = labels(&report);
        assert!(!text.contains(TOKEN), "{text}");
        assert!(!text.contains(PASSWORD), "{text}");
    }

    #[test]
    fn enabled_decides_what_an_unusable_or_absent_configuration_shows() {
        let home = tempfile::tempdir().unwrap();
        let absent = resolve(home.path(), &[], ProviderEnabled::Auto);
        assert_eq!(absent.verdict, ClaudeVerdict::NotConfigured);
        assert_eq!(absent.code, Some("claude.no_usable_credential"));
        assert_eq!(absent.state(), ProviderState::Disabled);
        assert!(absent.listed_rows().is_empty());
        let on = resolve(home.path(), &[], ProviderEnabled::On);
        assert_eq!(on.state(), ProviderState::Unavailable);
        assert!(
            on.guidance
                .as_deref()
                .unwrap()
                .contains("ANTHROPIC_API_KEY")
        );

        let off = resolve(
            home.path(),
            &[("ANTHROPIC_API_KEY", TOKEN)],
            ProviderEnabled::Off,
        );
        assert_eq!(off.verdict, ClaudeVerdict::Ready);
        assert_eq!(off.state(), ProviderState::Disabled);
        assert!(off.listed_rows().is_empty());

        let refused = resolve(
            home.path(),
            &[("ANTHROPIC_AUTH_TOKEN", OAUTH_SHAPED)],
            ProviderEnabled::Auto,
        );
        assert_eq!(refused.verdict, ClaudeVerdict::Refused);
        assert_eq!(refused.code, Some("claude.oauth_shaped_token"));
        assert_eq!(refused.state(), ProviderState::Unavailable);
        assert!(refused.endpoint.is_none());
        assert!(!labels(&refused).contains(OAUTH_SHAPED));
    }

    #[test]
    fn versions_compare_by_number() {
        let cli = |version: &str| ClaudeCli {
            path: PathBuf::from("/bin/claude"),
            version: Some(version.into()),
        };
        assert_eq!(cli(TESTED_CLAUDE_VERSION).drift(), None);
        assert_eq!(cli("2.1.99").drift(), None);
        assert_eq!(
            cli("2.1.400").drift().as_deref(),
            Some("2.1.400 is newer than the tested 2.1.341")
        );
        assert_eq!(
            cli("2.0.9").drift().as_deref(),
            Some("2.0.9 is older than 2.1.0, the oldest version Quip expects")
        );
        let unknown = ClaudeCli {
            path: PathBuf::from("/bin/claude"),
            version: None,
        };
        assert_eq!(unknown.drift(), None);
    }

    #[test]
    fn claude_codes_answer_agrees_only_with_the_same_credential() {
        let agrees_plain = |kind, status: &AuthStatus| agrees(kind, false, status);
        let status = |method: &str, source: Option<&str>| AuthStatus {
            logged_in: true,
            auth_method: method.into(),
            api_key_source: source.map(str::to_owned),
            api_provider: Some("firstParty".into()),
        };
        let key = status("api_key", Some("ANTHROPIC_API_KEY"));
        let token = status("oauth_token", None);
        let both = status("oauth_token", Some("ANTHROPIC_API_KEY"));
        assert!(agrees_plain(CredentialKind::ApiKey, &key));
        assert!(!agrees_plain(CredentialKind::ApiKey, &token));
        assert!(agrees_plain(CredentialKind::AuthToken, &token));
        assert!(agrees_plain(CredentialKind::AuthToken, &both));
        assert!(agrees_plain(CredentialKind::Both, &both));
        assert!(!agrees_plain(CredentialKind::Both, &token));
        assert!(!agrees_plain(
            CredentialKind::AuthToken,
            &status("claude.ai", None)
        ));
        // A helper agrees with Claude Code's own helper answer, whichever
        // slots it fills, and nothing else does.
        let helper = status("api_key_helper", Some("apiKeyHelper"));
        assert!(agrees(CredentialKind::Both, true, &helper));
        assert!(agrees(CredentialKind::ApiKey, true, &helper));
        assert!(!agrees(CredentialKind::Both, true, &both));
        assert!(!agrees_plain(CredentialKind::ApiKey, &helper));
        let signed_out = AuthStatus {
            logged_in: false,
            ..token
        };
        assert!(!agrees_plain(CredentialKind::AuthToken, &signed_out));
    }
}
