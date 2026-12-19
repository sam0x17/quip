//! Codex as the user's Codex configuration gives it to Quip, resolved in
//! this process with its own environment and working directory (EP §6.8,
//! §8.1, §8.2): `quip provider`, `quip doctor` and the CLI's model flags.
//!
//! Only labels leave a report. The credential values stay inside the
//! provider it keeps for the reachability check and in the loaded
//! configuration the explicit `codex login status` check scrubs with.

use super::codex::{
    CODEX_PREFIX, CachingSpawner, CodexStatics, ListingPath, RowLabels, codex_model, codex_slots,
    listing, load_catalog,
};
use super::codex_pipe::{Selection, login_label};
use super::report::{ReportedModel, compare_versions};
use crate::settings::{CodexProviderSettings, ProviderEnabled, ProvidersSettings};
use quip_external_config::{
    EnvView, ExplicitQuery, Notice, Platform, RealFs, Spawner,
    claude::credentials::Reason,
    codex::{
        self as codex_config, MIN_CODEX_VERSION, NEWEST_TESTED_CODEX_VERSION,
        TESTED_CODEX_VERSIONS,
        catalog::CatalogSource,
        credentials::{self as resolver, CodexConfig, CodexCredentials, CodexOverrides, Verdict},
        layers::CodexInput,
        login::{LoginState, leading_phrase, login_state},
        provider::{ProviderChoice, ProviderSource, printable},
        transport::{LoginKind, PipeKind, TransportChoice},
    },
    command::CredentialCache,
    guidance::{CODEX_NEEDS_CODEX_LOGIN, CODEX_SUBSCRIPTION_GATEWAY},
    spawn::{codex_version, find_program},
};
use quip_models::external::http::{HttpPlan, ResponsesEndpoint};
use quip_models::wire::{
    anthropic::Reachability,
    codex_pipe::{self as pipe_wire, CodexPipe, DaemonPresence, SweepReport},
    responses::{ResponsesProvider, ResponsesSettings},
};
use quip_types::{Billing, ChatModel, CredentialSlot, ProviderState};
use std::path::{Path, PathBuf};

/// What the resolver decided, before `[providers.codex] enabled` applies.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CodexVerdict {
    Ready,
    NotConfigured,
    Unsupported,
    Refused,
}

/// The installed `codex`, when one is on `PATH`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodexCli {
    pub path: PathBuf,
    /// `None` when `codex --version` failed.
    pub version: Option<String>,
}

impl CodexCli {
    /// A notice when the version is not one Quip tested: newer than the
    /// newest tested, between tested ones, or older than the oldest one
    /// Quip expects (EP §4.7). The two paths keep their own lists: reading
    /// Codex's configuration ([`TESTED_CODEX_VERSIONS`]) and the Codex pipe
    /// (`TESTED_CODEX_PIPE`, CP §12.3), and the line names each that
    /// doesn't cover the version.
    pub fn drift(&self) -> Option<String> {
        use quip_models::wire::codex_pipe::TESTED_CODEX_PIPE;
        let version = self.version.as_deref()?;
        let tested = TESTED_CODEX_VERSIONS.join(", ");
        let configuration = if compare_versions(version, NEWEST_TESTED_CODEX_VERSION).is_gt() {
            Some(format!(
                "{version} is newer than the tested {NEWEST_TESTED_CODEX_VERSION}"
            ))
        } else if compare_versions(version, MIN_CODEX_VERSION).is_lt() {
            Some(format!(
                "{version} is older than {MIN_CODEX_VERSION}, the oldest version Quip expects"
            ))
        } else if !TESTED_CODEX_VERSIONS.contains(&version) {
            Some(format!(
                "{version} is untested (configuration reading tested on {tested})"
            ))
        } else {
            None
        };
        let pipe = (!TESTED_CODEX_PIPE.contains(&version)).then(|| {
            format!(
                "the Codex pipe was tested on {} and calibrates {version} before its first step",
                TESTED_CODEX_PIPE.join(", ")
            )
        });
        match (configuration, pipe) {
            (None, None) => None,
            (Some(configuration), None) => Some(configuration),
            (None, Some(pipe)) => Some(format!(
                "{version}: configuration reading tested on {tested}; {pipe}"
            )),
            (Some(configuration), Some(pipe)) => Some(format!("{configuration}; {pipe}")),
        }
    }
}

/// What `codex login status` said (EP §4.3.4 step 5.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CodexLoginCheck {
    /// It narrowed Quip's `codex.needs_codex_login` into this code.
    Refined(&'static str),
    /// Its leading phrase, which changes nothing Quip decided; empty when
    /// it printed no known phrase.
    Reported(&'static str),
    /// `codex` is not on `PATH`.
    NoCli,
    /// The command failed to run.
    Failed(String),
}

/// The provider a report resolved, as labels.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderLabel {
    pub id: String,
    /// Where the id was chosen, such as `model_provider in ~/.codex/config.toml`.
    pub source: String,
}

/// Where the endpoint is and where its base URL came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodexEndpointLabel {
    /// `scheme://host[:port]/path`, without userinfo, query or fragment.
    pub url: String,
    pub host: String,
    pub source: String,
}

/// The Codex pipe as a report sees it (CP §3.2, §9.3, §14.4): labels
/// only, from files, unless a check connected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PipeReport {
    /// The transport rule's choice.
    pub choice: TransportChoice,
    /// The kind the pipe serves, when it is the route.
    pub kind: Option<PipeKind>,
    /// The daemon socket: `running`, `not running`, or why Quip won't use
    /// it; `None` when the rule didn't ask.
    pub daemon: Option<String>,
    /// The login the pipe read: "ChatGPT login (plus)".
    pub login: Option<String>,
    /// The user's global AGENTS.md, which Codex adds to every thread.
    pub agents: Option<AgentsBlock>,
    /// The highest configuration layer with an `[otel]` table.
    pub otel: Option<String>,
    /// What a check's connection heard, when it connected.
    pub server: Option<DaemonReport>,
}

/// `$CODEX_HOME/AGENTS.override.md` or `AGENTS.md`: its path label, size
/// and digest, never its text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentsBlock {
    pub path: String,
    pub bytes: u64,
    /// The first 12 hex digits of its SHA-256.
    pub digest: String,
}

/// What `initialize` told a check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DaemonReport {
    pub version: Option<String>,
    pub tested: bool,
    pub too_old: bool,
    /// The daemon's originator, from its user agent (CP §14.4).
    pub originator: Option<String>,
}

/// Codex for this process's environment and a working directory.
pub struct CodexReport {
    pub enabled: ProviderEnabled,
    pub verdict: CodexVerdict,
    /// The reason code when not ready.
    pub code: Option<&'static str>,
    /// The guidance for `code` (EP §4.5).
    pub guidance: Option<String>,
    /// `CODEX_HOME`, as a label, when there is one.
    pub codex_home: Option<String>,
    /// `[providers.codex] profile`.
    pub profile: Option<String>,
    pub provider: Option<ProviderLabel>,
    pub endpoint: Option<CodexEndpointLabel>,
    pub credentials: Vec<CredentialSlot>,
    /// Where the bearer comes from, such as `GATEWAY_KEY from the
    /// environment (env_key of model_providers.gateway)`.
    pub credential: Option<String>,
    /// Header names, never values.
    pub headers: Vec<String>,
    /// Query parameter names, never values.
    pub query: Vec<String>,
    pub billing: Option<Billing>,
    pub catalog: Option<CatalogSource>,
    /// The default model's internal id and where it was chosen.
    pub default_model: Option<(String, String)>,
    pub models: Vec<ReportedModel>,
    /// Catalog models hidden because Quip can't drive them yet.
    pub not_drivable: Vec<String>,
    pub notices: Vec<Notice>,
    settings: CodexProviderSettings,
    choice: Option<ProviderChoice>,
    client: Option<ResponsesProvider>,
    config: Option<CodexConfig>,
    statics: CodexStatics,
    env: EnvView,
    /// What the last `codex login status` said.
    login: Option<LoginState>,
    /// The Codex pipe, unless Codex is off.
    pub pipe: Option<PipeReport>,
    /// `CODEX_HOME`'s path.
    home: Option<PathBuf>,
    /// `$QUIP_STATE/codex-pipe`, for a check that connects.
    pipe_state: Option<PathBuf>,
    /// At least one listed model takes a companion pipe on a direct gateway.
    pub gateway_pipe: bool,
    /// A daemon failure leaves ordinary Responses models usable.
    pub(super) mixed_gateway: bool,
}

impl CodexReport {
    /// Resolves Codex for `env` and `cwd` under `settings`. It reads files,
    /// and for a usable provider the catalog, which may run `codex
    /// --version` and `codex debug models --bundled` through `spawner`, each
    /// with a fresh, empty temporary home (EP §4.1.4). Nothing is sent.
    pub fn resolve(
        env: EnvView,
        cwd: &Path,
        settings: &ProvidersSettings,
        spawner: &dyn Spawner,
    ) -> Self {
        Self::resolve_with(env, cwd, settings, Some(spawner), None, DaemonPresence::of)
    }

    /// [`Self::resolve`] for the daemon's Recheck: an `[auth]` command runs
    /// through the daemon's `commands`, so the probe sends the token the
    /// chat's next request sends, and a fresh one is not run again.
    pub(crate) fn resolve_sharing(
        env: EnvView,
        cwd: &Path,
        settings: &ProvidersSettings,
        spawner: &dyn Spawner,
        commands: &CredentialCache,
    ) -> Self {
        Self::resolve_with(
            env,
            cwd,
            settings,
            Some(spawner),
            Some(commands),
            DaemonPresence::of,
        )
    }

    /// [`Self::resolve`] without the catalog: it reads files and runs
    /// nothing, and lists no model. `quip provider list` uses it while Codex
    /// is off, which hides it everywhere (EP §4.1.5).
    pub fn resolve_without_catalog(env: EnvView, cwd: &Path, settings: &ProvidersSettings) -> Self {
        Self::resolve_with(env, cwd, settings, None, None, DaemonPresence::of)
    }

    /// The daemon's presence for `CODEX_HOME` comes from `presence`.
    fn resolve_with(
        env: EnvView,
        cwd: &Path,
        settings: &ProvidersSettings,
        spawner: Option<&dyn Spawner>,
        commands: Option<&CredentialCache>,
        presence: impl Fn(&Path) -> DaemonPresence,
    ) -> Self {
        let settings = &settings.codex;
        let mut report = Self {
            enabled: settings.enabled,
            verdict: CodexVerdict::NotConfigured,
            code: None,
            guidance: None,
            codex_home: None,
            profile: settings.profile.clone(),
            provider: None,
            endpoint: None,
            credentials: Vec::new(),
            credential: None,
            headers: Vec::new(),
            query: Vec::new(),
            billing: None,
            catalog: None,
            default_model: None,
            models: Vec::new(),
            not_drivable: Vec::new(),
            notices: Vec::new(),
            settings: settings.clone(),
            choice: None,
            client: None,
            config: None,
            statics: CodexStatics::default(),
            env,
            login: None,
            pipe: None,
            home: None,
            pipe_state: None,
            gateway_pipe: false,
            mixed_gateway: false,
        };
        report.resolve_into(cwd, settings, spawner, commands, &presence);
        if let Some(home) = report.home.clone() {
            report.apply_transport_with(spawner, || presence(&home));
        }
        report
    }

    fn resolve_into(
        &mut self,
        cwd: &Path,
        settings: &CodexProviderSettings,
        spawner: Option<&dyn Spawner>,
        commands: Option<&CredentialCache>,
        presence: impl FnOnce(&Path) -> DaemonPresence,
    ) {
        let report = self;
        let home = match codex_config::home(&report.env, &RealFs) {
            Ok(home) => home,
            Err(error) => {
                report.code = Some(error.reason());
                report.guidance = Some(error.to_string());
                return;
            }
        };
        report.codex_home = Some(
            quip_external_config::label(&home.path, &report.env)
                .as_str()
                .to_owned(),
        );
        report.home = Some(home.path.clone());
        let config = CodexConfig::load(&CodexInput {
            env: &report.env,
            fs: &RealFs,
            home: &home,
            cwd,
            platform: Platform::current(),
            profile: settings.profile.as_deref(),
        });
        report.notices.extend(config.view.notices.iter().cloned());
        report.notices.extend(
            config
                .view
                .errors
                .iter()
                .chain(&config.errors)
                .map(|error| Notice {
                    code: "codex.config_error",
                    text: error.to_string(),
                }),
        );
        let resolved = resolver::resolve(
            &config,
            &report.env,
            CodexOverrides {
                credential_env: settings.credential_env.as_deref(),
            },
        );
        report.notices.extend(resolved.notices);
        report.provider = Some(ProviderLabel {
            id: printable(&resolved.provider.id).to_owned(),
            source: provider_source(&resolved.provider),
        });
        report.choice = Some(resolved.provider);
        let mut endpoint = match resolved.verdict {
            Verdict::Ready(endpoint) => endpoint,
            Verdict::NotConfigured(reason) => {
                report.reason(CodexVerdict::NotConfigured, reason);
                report.config = Some(config);
                return;
            }
            Verdict::Unsupported(reason) => {
                report.reason(CodexVerdict::Unsupported, reason);
                report.config = Some(config);
                return;
            }
            Verdict::Refused(reason) => {
                report.reason(CodexVerdict::Refused, reason);
                report.config = Some(config);
                return;
            }
        };
        report.verdict = CodexVerdict::Ready;
        // A forced pipe chooses its own catalog below. A provisional direct
        // listing would reject a catalog made up entirely of Lite models.
        if report.enabled != ProviderEnabled::Off
            && settings.transport == crate::settings::CodexTransportSetting::CodexPipe
        {
            report.config = Some(config);
            return;
        }
        report.credentials = codex_slots(&endpoint);
        report.credential = endpoint
            .bearer
            .as_ref()
            .map(|credential| credential.label(&endpoint.provider_id));
        report.headers = endpoint
            .headers
            .iter()
            .map(|header| header.name.clone())
            .collect();
        report.query = endpoint
            .query
            .iter()
            .map(|(name, _)| name.clone())
            .collect();
        report.endpoint = Some(CodexEndpointLabel {
            url: endpoint.base_url.as_string(),
            host: endpoint.base_url.host.clone(),
            source: endpoint.base_url_source.clone(),
        });
        report.billing = Some(endpoint.billing);
        let Some(spawner) = spawner else {
            report.config = Some(config);
            return;
        };
        let catalog = report.catalog_for(&config, spawner);
        let path = ListingPath::direct(&config, &catalog.entries, settings, &endpoint, || {
            presence(&home.path)
        });
        let Some(wire) = report.list(
            &config,
            catalog,
            path,
            &RowLabels::direct(&endpoint),
            endpoint.base_url.port,
        ) else {
            report.config = Some(config);
            return;
        };
        if let Some(commands) = commands
            && let Some(bearer) = &mut endpoint.bearer
        {
            bearer.value.share(commands);
        }
        // A credential command runs before the probe's deadline starts, so
        // one that takes long says so on stderr (EP §4.2.5).
        let plan = HttpPlan::responses(ResponsesEndpoint::from_codex(*endpoint))
            .with_wait_notice(super::command_wait_notice());
        match ResponsesProvider::from_plan(plan, ResponsesSettings::new(wire)) {
            Ok(client) => report.client = Some(client),
            Err(error) => {
                report.verdict = CodexVerdict::Unsupported;
                report.code = Some("codex.client");
                report.guidance = Some(format!(
                    "Quip could not prepare the Codex client ({:?}).",
                    error.kind
                ));
            }
        }
        report.config = Some(config);
    }

    fn catalog_for(
        &self,
        config: &CodexConfig,
        spawner: &dyn Spawner,
    ) -> codex_config::catalog::CatalogLoad {
        let caching = CachingSpawner::new(spawner, &self.statics);
        load_catalog(config, &self.env, &caching).0
    }

    /// Lists the models for `path`, with `labels`
    /// on their rows. Returns the first model's slug, or `None`, with the
    /// reason, when none can be driven.
    fn list(
        &mut self,
        config: &CodexConfig,
        catalog: codex_config::catalog::CatalogLoad,
        path: ListingPath,
        labels: &RowLabels,
        port: Option<u16>,
    ) -> Option<String> {
        self.catalog = Some(catalog.source);
        // A forced pipe lists again after the direct listing: only the
        // last listing's notes stand.
        self.notices.retain(|notice| {
            !matches!(
                notice.code,
                "codex.catalog_error"
                    | "codex.default_replaced"
                    | "codex.pipe_catalog"
                    | "codex.gateway_pipe"
            )
        });
        self.notices
            .extend(catalog.errors.iter().map(|error| Notice {
                code: "codex.catalog_error",
                text: error.to_string(),
            }));
        let settings = &self.settings;
        let listed = listing(config, &catalog.entries, path, settings);
        for slug in &listed.missing {
            self.notices.push(Notice {
                code: "codex.pipe_catalog",
                text: format!("{slug} is missing from the Codex pipe catalog."),
            });
        }
        if let ListingPath::Gateway {
            problem: Some(reason),
            ..
        } = path
            && !listed.not_drivable.is_empty()
        {
            self.notices.push(Notice {
                code: "codex.gateway_pipe",
                text: reason.into(),
            });
        }
        self.gateway_pipe = listed.models.iter().any(|model| path.needs_pipe(model));
        self.mixed_gateway =
            self.gateway_pipe && listed.models.iter().any(|model| !path.needs_pipe(model));
        let gateway = self.gateway_pipe.then(|| {
            self.notices.push(Notice {
                code: "codex.gateway_pipe",
                text: "Models requiring Responses Lite or code-only tools use the Codex pipe through the same gateway.".into(),
            });
            labels.gateway(port)
        });
        let models: Vec<_> = listed
            .models
            .iter()
            .map(|model| {
                let route = gateway
                    .as_ref()
                    .filter(|_| path.needs_pipe(model))
                    .unwrap_or(labels);
                codex_model(config, model, settings, route)
            })
            .collect();
        self.default_model = listed.default.as_ref().map(|slug| {
            (
                format!("{CODEX_PREFIX}{slug}"),
                listed.default_source.clone(),
            )
        });
        if let Some(note) = listed.default_note.clone() {
            self.notices.push(Notice {
                code: "codex.default_replaced",
                text: note,
            });
        }
        self.not_drivable = listed.not_drivable.clone();
        self.models = models
            .iter()
            .map(|model| ReportedModel {
                row: model.row.clone(),
                max_output_tokens: codex_config::models::PROVIDER_MAX_OUTPUT,
                compaction_trigger: model
                    .row
                    .context
                    .as_ref()
                    .and_then(|context| model.policy(context.default))
                    .map(|policy| policy.trigger_tokens()),
            })
            .collect();
        let Some(first) = models.first() else {
            self.verdict = CodexVerdict::Unsupported;
            if let ListingPath::Gateway {
                problem: Some(reason),
                ..
            } = path
            {
                self.code = Some("codex.gateway_pipe");
                self.guidance = Some(reason.into());
                return None;
            }
            if matches!(path, ListingPath::Pipe { .. }) {
                self.code = Some("codex.pipe_catalog");
                self.guidance = Some(super::codex::NO_PIPE_MODELS.into());
                return None;
            }
            self.code = Some("codex.no_models");
            self.guidance = Some(
                "Quip found no Codex model it can drive: set model in Codex's config.toml, or \
                 list one in [providers.codex] models."
                    .into(),
            );
            return None;
        };
        first.row.display_id.clone()
    }

    /// Applies the transport rule (CP §3.1) to the verdict as it stands,
    /// probing the daemon socket by files only. A login the rule needs
    /// read first is read by [`Self::check_pipe`].
    fn apply_transport(&mut self, spawner: Option<&dyn Spawner>) {
        let Some(home) = self.home.clone() else {
            return;
        };
        self.apply_transport_with(spawner, || DaemonPresence::of(&home));
    }

    /// [`Self::apply_transport`] with the daemon's presence from `presence`.
    fn apply_transport_with(
        &mut self,
        spawner: Option<&dyn Spawner>,
        presence: impl FnOnce() -> DaemonPresence,
    ) {
        if self.enabled == ProviderEnabled::Off {
            return;
        }
        let (Some(_), Some(provider)) = (&self.home, self.choice.clone()) else {
            return;
        };
        let verdict = self.as_verdict(&provider);
        let mut selection =
            Selection::of_kind(verdict, self.login_kind(), &self.settings, presence);
        if self.gateway_pipe {
            selection.presence = Some(DaemonPresence::Running);
        }
        self.select(selection, spawner);
    }

    /// Applies a selection: the route, the reason or the hint it gives.
    fn select(&mut self, selection: Selection, spawner: Option<&dyn Spawner>) {
        let home = self
            .codex_home
            .clone()
            .unwrap_or_else(|| "CODEX_HOME".into());
        let mut pipe = PipeReport {
            choice: selection.choice,
            kind: None,
            daemon: selection.presence.as_ref().map(|presence| match presence {
                DaemonPresence::Running => "running".into(),
                DaemonPresence::NotRunning => "not running".into(),
                DaemonPresence::Untrusted(reason) => format!("not trusted: {reason}"),
            }),
            login: None,
            agents: self
                .home
                .as_deref()
                .and_then(agents_block)
                .map(|mut block| {
                    block.path = quip_external_config::label(Path::new(&block.path), &self.env)
                        .as_str()
                        .to_owned();
                    block
                }),
            otel: self
                .config
                .as_ref()
                .and_then(|config| config.view.otel_layer())
                .map(|layer| layer.as_str().to_owned()),
            server: self.pipe.as_ref().and_then(|pipe| pipe.server.clone()),
        };
        match selection.choice {
            TransportChoice::Direct | TransportChoice::Refine => {}
            TransportChoice::Guidance { hint } => {
                if let (Some(hint), Some(guidance)) = (hint, &mut self.guidance) {
                    guidance.push(' ');
                    guidance.push_str(hint.guidance().text);
                }
            }
            TransportChoice::Blocked { block } => {
                let (code, text) = selection.blocked(block, &home);
                self.clear_route();
                self.verdict = if block.not_configured() {
                    CodexVerdict::NotConfigured
                } else {
                    CodexVerdict::Unsupported
                };
                self.code = Some(code);
                self.guidance = Some(text);
            }
            TransportChoice::Pipe { kind } => {
                pipe.kind = Some(kind);
                pipe.login = Some(login_label(kind, selection.plan.as_deref()));
                let provider_id = selection.resolved.provider.id.clone();
                self.clear_route();
                self.verdict = CodexVerdict::Ready;
                self.code = None;
                self.guidance = None;
                self.billing = Some(match kind {
                    PipeKind::ApiKeyLogin => Billing::Metered,
                    _ => Billing::Unknown,
                });
                if let (Some(spawner), Some(config)) = (spawner, self.config.take()) {
                    let path = ListingPath::Pipe {
                        openai: config.is_openai_provider(&provider_id),
                        chatgpt: kind == PipeKind::Chatgpt,
                    };
                    let catalog = self.catalog_for(&config, spawner);
                    self.list(
                        &config,
                        catalog,
                        path,
                        &RowLabels::pipe(kind, &provider_id),
                        None,
                    );
                    self.config = Some(config);
                }
            }
        }
        self.pipe = Some(pipe);
    }

    /// The verdict's kind for the transport rule: [`LoginKind::Direct`]
    /// for a ready report, whose endpoint and credential the report keeps
    /// apart from [`Self::as_verdict`].
    fn login_kind(&self) -> LoginKind {
        match self.verdict {
            CodexVerdict::Ready => LoginKind::Direct,
            _ => LoginKind::from_code(Some(self.code.unwrap_or("codex"))),
        }
    }

    /// The verdict as the report holds it, for the transport rule, which
    /// takes its kind from [`Self::login_kind`].
    fn as_verdict(&self, provider: &ProviderChoice) -> CodexCredentials {
        let reason = || Reason {
            code: self.code.unwrap_or("codex"),
            text: self.guidance.clone().unwrap_or_default(),
        };
        CodexCredentials {
            provider: provider.clone(),
            verdict: match self.verdict {
                // The rule reads a ready report's kind from `login_kind`;
                // the endpoint stays with the report.
                CodexVerdict::Ready => Verdict::Unsupported(Reason {
                    code: "",
                    text: String::new(),
                }),
                CodexVerdict::NotConfigured => Verdict::NotConfigured(reason()),
                CodexVerdict::Unsupported => Verdict::Unsupported(reason()),
                CodexVerdict::Refused => Verdict::Refused(reason()),
            },
            notices: Vec::new(),
        }
    }

    /// Forgets the direct route: its endpoint, credential and models.
    fn clear_route(&mut self) {
        self.client = None;
        self.endpoint = None;
        self.credentials.clear();
        self.credential = None;
        self.headers.clear();
        self.query.clear();
        self.billing = None;
        self.models.clear();
        self.gateway_pipe = false;
        self.mixed_gateway = false;
        self.default_model = None;
        self.not_drivable.clear();
    }

    /// Where a check's connection keeps the pipe's leases: Quip's
    /// `$QUIP_STATE/codex-pipe`. Without it no check connects.
    pub fn set_pipe_state(&mut self, state: PathBuf) {
        self.pipe_state = Some(state);
    }

    /// Whether the pipe is in play: its route, a login to read through it,
    /// or a reason it gave.
    pub fn pipe_in_play(&self) -> bool {
        self.gateway_pipe
            || self.pipe.as_ref().is_some_and(|pipe| {
                matches!(
                    pipe.choice,
                    TransportChoice::Pipe { .. }
                        | TransportChoice::Refine
                        | TransportChoice::Blocked { .. }
                )
            })
    }

    /// A pipe for this report's `CODEX_HOME`, when the daemon socket is
    /// there and Quip's state is known.
    fn connectable(&self) -> Option<CodexPipe> {
        let pipe = self.pipe.as_ref()?;
        if pipe.daemon.as_deref() != Some("running") {
            return None;
        }
        let home = self.home.as_ref()?;
        let state = self.pipe_state.as_ref()?;
        Some(CodexPipe::new(home, state, env!("CARGO_PKG_VERSION")))
    }

    /// Connects to the daemon for an explicit check (CP §3.5): its version
    /// and originator, and the login through `account/read {refreshToken:
    /// false}`, which refines a provider that needs the Codex login. The
    /// connection sweeps leftovers, as every connection does (CP §14.2).
    /// `None` when there is nothing to connect to; the error's text when the
    /// connection failed.
    pub async fn check_pipe(
        &mut self,
        spawner: &dyn Spawner,
    ) -> Option<std::result::Result<(), String>> {
        let pipe = self.connectable()?;
        let wait = super::codex_pipe::LOGIN_WAIT;
        let info = match tokio::time::timeout(wait, pipe.server_info()).await {
            Ok(Ok(info)) => info,
            Ok(Err(error)) => return Some(Err(error.to_string())),
            Err(_) => return Some(Err("the daemon didn't answer in time".into())),
        };
        let version = info.codex_version();
        let server = DaemonReport {
            version: version.as_ref().map(ToString::to_string),
            tested: version.as_ref().is_some_and(pipe_wire::tested),
            too_old: version.as_ref().is_some_and(pipe_wire::too_old),
            originator: info.originator().map(str::to_owned),
        };
        if let Some(report) = &mut self.pipe {
            report.server = Some(server);
        }
        // The gateway supplies its own authentication. Checking the
        // user's separate Codex login cannot tell us anything about it.
        if self.gateway_pipe {
            return Some(Ok(()));
        }
        let account = match tokio::time::timeout(wait, pipe.account()).await {
            Ok(Ok(account)) => account,
            Ok(Err(error)) => return Some(Err(error.to_string())),
            Err(_) => return Some(Err("the daemon didn't answer in time".into())),
        };
        let refine = self
            .pipe
            .as_ref()
            .is_some_and(|pipe| pipe.choice == TransportChoice::Refine);
        if refine && let (Some(provider), Some(home)) = (self.choice.clone(), self.home.clone()) {
            let verdict = self.as_verdict(&provider);
            let label = self.codex_home.clone().unwrap_or_default();
            let kind = self.login_kind();
            let selection =
                Selection::of_kind(verdict, kind, &self.settings, || DaemonPresence::Running)
                    .refined(account.as_ref(), &label, &self.settings, || {
                        DaemonPresence::of(&home)
                    });
            if let Some(reason) = selection.resolved.verdict.reason() {
                self.code = Some(reason.code);
                self.guidance = Some(reason.text.clone());
                self.verdict = match selection.resolved.verdict {
                    Verdict::NotConfigured(_) => CodexVerdict::NotConfigured,
                    Verdict::Refused(_) => CodexVerdict::Refused,
                    _ => CodexVerdict::Unsupported,
                };
            }
            self.select(selection, Some(spawner));
        } else if let Some(report) = &mut self.pipe
            && let Some(kind) = report.kind
        {
            let plan = account
                .as_ref()
                .and_then(|account| account.plan_type.clone());
            report.login = Some(login_label(kind, plan.as_deref()));
        }
        Some(Ok(()))
    }

    /// Whether Quip's state holds leases of this `CODEX_HOME` that no live
    /// pipe holds: threads an ended Quip left in the daemon (CP §14.2).
    pub fn leftovers(&self) -> bool {
        match (&self.pipe_state, &self.home) {
            (Some(state), Some(home)) => pipe_wire::has_leftovers(state, home),
            _ => false,
        }
    }

    /// `quip provider doctor codex --release`: releases those threads.
    /// `None` when the daemon socket isn't there or Quip's state is
    /// unknown.
    pub async fn release(&self) -> Option<std::result::Result<SweepReport, String>> {
        let pipe = self.connectable()?;
        Some(pipe.sweep().await.map_err(|error| error.to_string()))
    }

    fn reason(&mut self, verdict: CodexVerdict, reason: Reason) {
        self.verdict = verdict;
        self.code = Some(reason.code);
        self.guidance = Some(reason.text);
    }

    /// What a chat started here sees, as the daemon decides it: `off`, and
    /// `auto` with nothing configured, hide Codex.
    pub fn state(&self) -> ProviderState {
        match (self.enabled, self.verdict) {
            (ProviderEnabled::Off, _) => ProviderState::Disabled,
            (_, CodexVerdict::Ready) => ProviderState::Ready,
            (ProviderEnabled::Auto, CodexVerdict::NotConfigured) => ProviderState::Disabled,
            _ => ProviderState::Unavailable,
        }
    }

    /// The rows a chat started here lists: none unless Codex is ready.
    pub fn listed_rows(&self) -> Vec<ChatModel> {
        if self.state() != ProviderState::Ready {
            return Vec::new();
        }
        self.models.iter().map(|model| model.row.clone()).collect()
    }

    /// The `codex` binary on this environment's `PATH`, and its version
    /// from `codex --version`, which runs with a fresh, empty home.
    pub fn cli(&self, spawner: &dyn Spawner) -> Option<CodexCli> {
        let path = find_program("codex", &self.env)?;
        let caching = CachingSpawner::new(spawner, &self.statics);
        Some(CodexCli {
            path,
            version: codex_version(&caching, &self.env),
        })
    }

    /// Runs the explicit `codex login status` cross-check (EP §4.3.4)
    /// through `spawner`, which must allow explicit queries. Only its
    /// leading phrase is kept. A `codex.needs_codex_login` verdict is
    /// refined by the answer.
    pub fn check_login(&mut self, spawner: &dyn Spawner) -> CodexLoginCheck {
        let Some(config) = &self.config else {
            return CodexLoginCheck::Failed("Codex's configuration could not be read".into());
        };
        if find_program("codex", &self.env).is_none() {
            return CodexLoginCheck::NoCli;
        }
        let scrubber = config.scrubber(&self.env, self.settings.credential_env.as_deref());
        let output =
            match spawner.run_explicit(ExplicitQuery::CodexLoginStatus, &self.env, &scrubber) {
                Ok(output) => output,
                Err(error) => return CodexLoginCheck::Failed(error.to_string()),
            };
        let phrase = leading_phrase(&output.stderr);
        let state = login_state(output.status, phrase);
        self.login = Some(state);
        if self.code != Some(CODEX_NEEDS_CODEX_LOGIN.code) {
            return CodexLoginCheck::Reported(phrase);
        }
        let Some(choice) = self.choice.clone() else {
            return CodexLoginCheck::Reported(phrase);
        };
        let refined = CodexCredentials {
            provider: choice,
            verdict: Verdict::NotConfigured(Reason {
                code: CODEX_NEEDS_CODEX_LOGIN.code,
                text: self.guidance.clone().unwrap_or_default(),
            }),
            notices: Vec::new(),
        }
        .refine(state, self.codex_home.as_deref().unwrap_or("CODEX_HOME"));
        let code = match refined.verdict {
            Verdict::Unsupported(reason) => {
                let code = reason.code;
                self.reason(CodexVerdict::Unsupported, reason);
                code
            }
            Verdict::NotConfigured(reason) if reason.code != CODEX_NEEDS_CODEX_LOGIN.code => {
                let code = reason.code;
                self.reason(CodexVerdict::NotConfigured, reason);
                code
            }
            _ => return CodexLoginCheck::Reported(phrase),
        };
        // The narrowed reason may be one the Codex pipe serves (CP §3.1).
        self.apply_transport(Some(spawner));
        CodexLoginCheck::Refined(code)
    }

    /// What the last [`Self::check_login`] heard from `codex login status`.
    pub(crate) fn login(&self) -> Option<LoginState> {
        self.login
    }

    /// Whether a ready endpoint answers and accepts the credential, with
    /// one free `GET <base>/models` (EP §8.1). `None` when there is no
    /// endpoint to ask. A non-first-party answer with subscription
    /// rate-limit headers adds the `codex.subscription_gateway` notice.
    pub async fn probe(&mut self) -> Option<Result<Reachability, String>> {
        let client = self.client.as_ref()?;
        let result = client.probe().await.map_err(|error| error.message);
        if client.memory().take_subscription_notice() {
            let host = self
                .endpoint
                .as_ref()
                .map_or("the endpoint", |endpoint| endpoint.host.as_str());
            self.notices.push(Notice {
                code: CODEX_SUBSCRIPTION_GATEWAY.code,
                text: CODEX_SUBSCRIPTION_GATEWAY.render(&[("host", host)]),
            });
        }
        Some(result)
    }
}

/// The global AGENTS.md Codex adds to every thread under `home` (CP §9.3):
/// `AGENTS.override.md` when it is there, else `AGENTS.md`. Only its size
/// and digest are kept.
fn agents_block(home: &Path) -> Option<AgentsBlock> {
    use sha2::{Digest, Sha256};
    const MAX_READ: u64 = 4 * 1024 * 1024;
    ["AGENTS.override.md", "AGENTS.md"]
        .into_iter()
        .map(|name| home.join(name))
        .find_map(|path| {
            let metadata = std::fs::metadata(&path).ok()?;
            if !metadata.is_file() {
                return None;
            }
            let digest = if metadata.len() <= MAX_READ {
                let bytes = std::fs::read(&path).ok()?;
                Sha256::digest(&bytes)
                    .iter()
                    .take(6)
                    .map(|byte| format!("{byte:02x}"))
                    .collect()
            } else {
                "too large to digest".into()
            };
            Some(AgentsBlock {
                path: path.to_string_lossy().into_owned(),
                bytes: metadata.len(),
                digest,
            })
        })
}

/// `model_provider in ~/.codex/config.toml`, or `Codex's default`.
fn provider_source(choice: &ProviderChoice) -> String {
    let file = choice
        .file
        .as_ref()
        .map_or_else(String::new, |file| file.as_str().to_owned());
    match choice.source {
        ProviderSource::Default => "Codex's default".into(),
        ProviderSource::Requirements => format!("pinned by {file}"),
        ProviderSource::Override => "--codex-provider".into(),
        ProviderSource::ManagedConfig
        | ProviderSource::ProfileConfig
        | ProviderSource::UserConfig
        | ProviderSource::SystemConfig => format!("model_provider in {file}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_external_config::{CliQuery, SpawnError, SpawnOutput};

    const KEY: &str = "quip-sentinel-codex-report-key-0001";
    const PASSWORD: &str = "quip-sentinel-codex-report-password";

    /// No `codex` runs.
    struct NoCodex;
    impl Spawner for NoCodex {
        fn run(&self, _: CliQuery, _: &EnvView) -> Result<SpawnOutput, SpawnError> {
            Err(SpawnError::NotFound)
        }
    }

    fn providers(enabled: ProviderEnabled) -> ProvidersSettings {
        let mut settings = ProvidersSettings::default();
        settings.codex.enabled = enabled;
        settings
    }

    fn resolve(home: &Path, config: &str, vars: &[(&str, &str)]) -> CodexReport {
        let codex = home.join(".codex");
        std::fs::create_dir_all(&codex).unwrap();
        std::fs::write(codex.join("config.toml"), config).unwrap();
        let env = EnvView::from_vars(
            [("HOME", home.to_str().unwrap()), ("PATH", "/nonexistent")]
                .into_iter()
                .chain(vars.iter().copied()),
        );
        CodexReport::resolve(env, home, &providers(ProviderEnabled::Auto), &NoCodex)
    }

    fn labels(report: &CodexReport) -> String {
        format!(
            "{:?} {:?} {:?} {:?} {:?} {:?} {:?} {:?} {:?} {:?} {:?} {:?} {:?}",
            report.verdict,
            report.code,
            report.guidance,
            report.codex_home,
            report.provider,
            report.endpoint,
            report.credentials,
            report.credential,
            report.headers,
            report.query,
            report.default_model,
            report.models,
            report.notices,
        )
    }

    #[test]
    fn a_gateway_report_names_everything_by_label() {
        let home = tempfile::tempdir().unwrap();
        let report = resolve(
            home.path(),
            &format!(
                "model = \"gpt-5.5\"\nmodel_provider = \"gateway\"\n\
                 [model_providers.gateway]\nname = \"Gateway\"\n\
                 base_url = \"https://user:{PASSWORD}@llm-gateway.example.com/v1\"\n\
                 env_key = \"GATEWAY_KEY\"\nquery_params = {{ \"api-key\" = \"{PASSWORD}\" }}\n\
                 http_headers = {{ \"X-Team\" = \"{PASSWORD}\" }}\n"
            ),
            &[("GATEWAY_KEY", KEY)],
        );
        assert_eq!(report.verdict, CodexVerdict::Ready, "{:?}", report.guidance);
        assert_eq!(report.state(), ProviderState::Ready);
        assert_eq!(report.codex_home.as_deref(), Some("~/.codex"));
        assert_eq!(
            report.provider,
            Some(ProviderLabel {
                id: "gateway".into(),
                source: "model_provider in ~/.codex/config.toml".into(),
            })
        );
        let endpoint = report.endpoint.as_ref().unwrap();
        assert_eq!(endpoint.url, "https://llm-gateway.example.com/v1");
        assert_eq!(endpoint.host, "llm-gateway.example.com");
        assert_eq!(
            report.credential.as_deref(),
            Some("GATEWAY_KEY from the environment (env_key of model_providers.gateway)")
        );
        assert_eq!(report.headers, ["x-team"]);
        assert_eq!(report.query, ["api-key"]);
        assert_eq!(report.billing, Some(Billing::Unknown));
        assert_eq!(report.catalog, Some(CatalogSource::Unavailable));
        // Without a catalog the configured model lists with Codex's
        // fallback window and minimal efforts.
        assert_eq!(
            report.default_model,
            Some((
                "codex/gpt-5.5".into(),
                "model in ~/.codex/config.toml".into()
            ))
        );
        let model = &report.models[0];
        assert_eq!(model.row.id, "codex/gpt-5.5");
        assert_eq!(model.row.context_tokens, 121_600);
        assert_eq!(model.max_output_tokens, 128_000);
        // Quip's output reserve, an eighth of the window, sets the trigger
        // below Codex's 115,200.
        assert_eq!(model.compaction_trigger, Some(106_400));
        assert_eq!(report.listed_rows().len(), 1);
        let text = labels(&report);
        assert!(!text.contains(KEY), "{text}");
        assert!(!text.contains(PASSWORD), "{text}");
    }

    #[test]
    fn a_chatgpt_backend_and_a_legacy_profile_are_unavailable_even_under_auto() {
        let home = tempfile::tempdir().unwrap();
        let backend = resolve(
            home.path(),
            "model_provider = \"gateway\"\n[model_providers.gateway]\nname = \"Gateway\"\n\
             base_url = \"https://ChatGPT.com./backend-api/codex\"\nenv_key = \"GATEWAY_KEY\"\n",
            &[("GATEWAY_KEY", KEY)],
        );
        assert_eq!(backend.verdict, CodexVerdict::Refused);
        assert_eq!(backend.code, Some("codex.chatgpt_backend"));
        assert_eq!(backend.state(), ProviderState::Unavailable);
        assert!(backend.endpoint.is_none() && backend.listed_rows().is_empty());

        let legacy = resolve(
            home.path(),
            "profile = \"work\"\n[profiles.work]\nmodel = \"gpt-5.5\"\n",
            &[("CODEX_API_KEY", KEY)],
        );
        assert_eq!(legacy.code, Some("codex.legacy_profile"));
        assert_eq!(legacy.state(), ProviderState::Unavailable);
        assert!(!labels(&legacy).contains(KEY));

        let unconfigured = resolve(home.path(), "", &[]);
        assert_eq!(unconfigured.code, Some("codex.needs_codex_login"));
        assert_eq!(unconfigured.state(), ProviderState::Disabled);
    }

    /// A forced pipe lists its models after the direct listing: only the
    /// pipe's notes stand, so a configured model the pipe drives isn't
    /// reported as replaced by another, and a catalog error isn't doubled.
    #[test]
    fn a_forced_pipe_keeps_no_note_of_the_direct_listing() {
        use crate::settings::CodexTransportSetting;
        use std::os::unix::fs::PermissionsExt;
        /// Codex 0.175's catalog shape: one plain model, one in the
        /// code-mode tool format the direct path can't drive.
        struct Catalog;
        impl Spawner for Catalog {
            fn run(&self, query: CliQuery, _: &EnvView) -> Result<SpawnOutput, SpawnError> {
                let stdout = match query {
                    CliQuery::CodexBundledModels => serde_json::json!({"models": [
                        {"slug": "gpt-5.5", "display_name": "GPT-5.5", "context_window": 272_000,
                         "visibility": "list", "priority": 2, "supported_in_api": true,
                         "default_reasoning_level": "medium",
                         "supported_reasoning_levels": [{"effort": "low", "description": "low"}]},
                        {"slug": "gpt-lite", "display_name": "GPT Lite", "context_window": 128_000,
                         "visibility": "list", "priority": 1, "supported_in_api": true,
                         "supported_reasoning_levels": [{"effort": "low", "description": "low"}],
                         "use_responses_lite": true, "tool_mode": "code_mode_only"},
                    ]})
                    .to_string(),
                    CliQuery::CodexVersion => "codex-cli 0.175.0\n".into(),
                    CliQuery::ClaudeVersion => return Err(SpawnError::NotFound),
                };
                Ok(SpawnOutput {
                    stdout: stdout.into_bytes(),
                })
            }
        }
        let home = tempfile::tempdir().unwrap();
        let bin = home.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        std::fs::write(bin.join("codex"), "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(bin.join("codex"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        let codex = home.path().join(".codex");
        std::fs::create_dir_all(&codex).unwrap();
        std::fs::write(
            codex.join("config.toml"),
            format!("model = \"gpt-lite\"\nmodel_provider = \"gw\"\n[model_providers.gw]\n\
             name = \"Gateway\"\nbase_url = \"http://127.0.0.1:9/v1\"\nexperimental_bearer_token = {KEY:?}\n"),
        )
        .unwrap();
        let report = |transport| {
            let mut settings = providers(ProviderEnabled::On);
            settings.codex.transport = transport;
            let env = EnvView::from_vars([
                ("HOME", home.path().to_str().unwrap()),
                ("PATH", bin.to_str().unwrap()),
                ("GW_KEY", KEY),
            ]);
            CodexReport::resolve_with(env, home.path(), &settings, Some(&Catalog), None, |_| {
                DaemonPresence::Running
            })
        };
        let replaced = |report: &CodexReport| {
            report
                .notices
                .iter()
                .filter(|notice| notice.code == "codex.default_replaced")
                .count()
        };

        let mixed = report(CodexTransportSetting::Auto);
        assert_eq!(mixed.verdict, CodexVerdict::Ready);
        assert!(mixed.gateway_pipe && mixed.pipe_in_play() && mixed.mixed_gateway);
        assert_eq!(
            mixed.pipe.as_ref().unwrap().daemon.as_deref(),
            Some("running")
        );
        assert_eq!(mixed.default_model.as_ref().unwrap().0, "codex/gpt-lite");
        assert_eq!(replaced(&mixed), 0);
        assert!(mixed.not_drivable.is_empty());
        let rows = mixed.listed_rows();
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[0].external.as_ref().unwrap().endpoint_label,
            "Codex pipe (127.0.0.1:9)"
        );
        assert_eq!(
            rows[1].external.as_ref().unwrap().endpoint_label,
            "127.0.0.1"
        );
        assert!(!labels(&mixed).contains(KEY));
        let direct = report(CodexTransportSetting::Direct);
        assert_eq!(
            direct
                .default_model
                .as_ref()
                .map(|(model, _)| model.as_str()),
            Some("codex/gpt-5.5")
        );
        assert_eq!(replaced(&direct), 1, "{:?}", direct.notices);

        let piped = report(CodexTransportSetting::CodexPipe);
        assert_eq!(piped.verdict, CodexVerdict::Ready, "{:?}", piped.guidance);
        assert_eq!(
            piped
                .default_model
                .as_ref()
                .map(|(model, _)| model.as_str()),
            Some("codex/gpt-lite")
        );
        assert_eq!(replaced(&piped), 0, "{:?}", piped.notices);
    }

    /// `transport = "codex-pipe"` over a provider with a credential Quip can
    /// send: the report follows the runtime, on the pipe while the daemon
    /// runs and not configured without it, and never names the direct
    /// endpoint or credential as the route.
    #[test]
    fn a_forced_pipe_over_a_usable_credential_reports_the_pipe_route_or_the_daemon() {
        use crate::settings::CodexTransportSetting;
        let home = tempfile::tempdir().unwrap();
        let codex = home.path().join(".codex");
        std::fs::create_dir_all(&codex).unwrap();
        std::fs::write(
            codex.join("config.toml"),
            "model = \"gpt-5.5\"\nmodel_provider = \"gw\"\n[model_providers.gw]\n\
             name = \"Gateway\"\nbase_url = \"http://127.0.0.1:9/v1\"\nenv_key = \"GW_KEY\"\n",
        )
        .unwrap();
        let report = |transport, presence: DaemonPresence| {
            let mut settings = providers(ProviderEnabled::On);
            settings.codex.transport = transport;
            let env = EnvView::from_vars([
                ("HOME", home.path().to_str().unwrap()),
                ("PATH", "/nonexistent"),
                ("GW_KEY", KEY),
            ]);
            CodexReport::resolve_with(env, home.path(), &settings, Some(&NoCodex), None, |_| {
                presence.clone()
            })
        };

        // Under auto the credential goes direct, and the report says so.
        let direct = report(CodexTransportSetting::Auto, DaemonPresence::Running);
        assert_eq!(direct.verdict, CodexVerdict::Ready);
        assert_eq!(
            direct.pipe.as_ref().unwrap().choice,
            TransportChoice::Direct
        );
        let fields = direct.provenance();
        assert!(
            fields
                .iter()
                .any(|field| field.name == "transport" && field.value == "direct"),
            "{fields:?}"
        );

        // Forced, without a daemon: the runtime's codex.pipe_daemon_not_running.
        let absent = report(CodexTransportSetting::CodexPipe, DaemonPresence::NotRunning);
        assert_eq!(absent.verdict, CodexVerdict::NotConfigured);
        assert_eq!(absent.code, Some("codex.pipe_daemon_not_running"));
        assert_eq!(absent.state(), ProviderState::Unavailable);
        assert!(absent.endpoint.is_none() && absent.credential.is_none());
        assert!(absent.client.is_none() && absent.models.is_empty());
        let fields = absent.provenance();
        assert!(
            !fields.iter().any(|field| field.name == "credential"),
            "{fields:?}"
        );

        // A missing catalog cannot be used even with a running daemon.
        let missing = report(CodexTransportSetting::CodexPipe, DaemonPresence::Running);
        assert_eq!(missing.code, Some("codex.pipe_catalog"));
        assert!(missing.models.is_empty() && missing.default_model.is_none());
        std::fs::write(
            codex.join("models.json"),
            r#"{"models":[{"slug":"gpt-5.5","visibility":"list"}]}"#,
        )
        .unwrap();
        let file = codex.join("config.toml");
        let prior = std::fs::read_to_string(&file).unwrap();
        std::fs::write(
            &file,
            format!(
                "model_catalog_json = {:?}\n{prior}",
                codex.join("models.json")
            ),
        )
        .unwrap();

        // Forced, with the daemon: the pipe, with Codex's own login.
        let piped = report(CodexTransportSetting::CodexPipe, DaemonPresence::Running);
        assert_eq!(piped.verdict, CodexVerdict::Ready, "{:?}", piped.guidance);
        assert_eq!(piped.code, None);
        let pipe = piped.pipe.as_ref().unwrap();
        assert_eq!(pipe.kind, Some(PipeKind::Forced));
        assert_eq!(pipe.daemon.as_deref(), Some("running"));
        assert!(piped.endpoint.is_none() && piped.client.is_none());
        let fields = piped.provenance();
        for (name, value) in [
            ("credential", "Codex's own login  (through the Codex pipe)"),
            ("transport", "Codex pipe"),
        ] {
            assert!(
                fields
                    .iter()
                    .any(|field| field.name == name && field.value == value),
                "{name}: {fields:?}"
            );
        }
        for report in [direct, absent, piped] {
            assert!(!labels(&report).contains(KEY));
        }

        // With no ordinary Responses models, transport selection must
        // still happen before checking the catalog for usable models.
        std::fs::write(
            codex.join("models.json"),
            r#"{"models":[{"slug":"gpt-5.5","visibility":"list","use_responses_lite":true}]}"#,
        )
        .unwrap();
        let direct = report(CodexTransportSetting::Direct, DaemonPresence::Running);
        assert_eq!(direct.code, Some("codex.no_models"));
        let absent = report(CodexTransportSetting::CodexPipe, DaemonPresence::NotRunning);
        assert_eq!(absent.code, Some("codex.pipe_daemon_not_running"));
        let lite = report(CodexTransportSetting::CodexPipe, DaemonPresence::Running);
        assert_eq!(lite.verdict, CodexVerdict::Ready, "{:?}", lite.guidance);
        assert_eq!(lite.models.len(), 1);
        assert_eq!(lite.pipe.unwrap().kind, Some(PipeKind::Forced));
        assert!(lite.endpoint.is_none() && lite.client.is_none());

        // A daemon the pipe can't run on fails the check of the login it
        // serves (CP §12.3), as the pipe refuses every request.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let check = |version: Option<&str>| {
            let mut piped = report(CodexTransportSetting::CodexPipe, DaemonPresence::Running);
            let pipe = piped.pipe.as_mut().unwrap();
            pipe.login = Some("Codex's own login".into());
            pipe.server = Some(DaemonReport {
                version: version.map(str::to_owned),
                tested: version == Some("0.175.0"),
                too_old: version == Some("0.174.0"),
                originator: None,
            });
            runtime.block_on(super::super::checks::codex_checks(
                &mut piped,
                &NoCodex,
                super::super::checks::Mode::Check,
            ))
        };
        let (lines, outcome) = check(Some("0.174.0"));
        assert_eq!(outcome, super::super::checks::Outcome::Unusable);
        assert!(
            lines
                .iter()
                .any(|line| line.name == "providers.codex.daemon"
                    && line
                        .detail
                        .ends_with("the oldest the Codex pipe runs on (codex.pipe_version)")),
            "{lines:?}"
        );
        let (lines, outcome) = check(None);
        assert_eq!(outcome, super::super::checks::Outcome::Unusable);
        assert!(
            lines
                .iter()
                .any(|line| line.name == "providers.codex.daemon"
                    && line.detail.contains("could not read the daemon version"))
        );
        let (_, outcome) = check(Some("0.175.0"));
        assert_eq!(outcome, super::super::checks::Outcome::Ok);
    }

    #[test]
    fn codex_versions_compare_with_the_tested_one() {
        let cli = |version: &str| CodexCli {
            path: PathBuf::from("/bin/codex"),
            version: Some(version.into()),
        };
        // Tested for both paths: no line.
        assert_eq!(cli("0.175.0").drift(), None);
        assert_eq!(cli("0.177.3").drift(), None);
        // Between two tested versions is untested too.
        assert_eq!(
            cli("0.176.2").drift().as_deref(),
            Some(
                "0.176.2 is untested (configuration reading tested on 0.175.0, 0.177.3); the \
                 Codex pipe was tested on 0.175.0, 0.177.3, 0.177.4 and calibrates 0.176.2 before its first step"
            )
        );
        // The pipe gate alone doesn't qualify configuration reading.
        assert_eq!(
            cli("0.177.4").drift().as_deref(),
            Some("0.177.4 is newer than the tested 0.177.3")
        );
        assert_eq!(
            cli("0.169.0")
                .drift()
                .as_deref()
                .map(|line| line.split("; ").next().unwrap()),
            Some("0.169.0 is older than 0.170.0, the oldest version Quip expects")
        );
    }
}
