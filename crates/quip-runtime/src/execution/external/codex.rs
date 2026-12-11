//! Models the user's Codex configuration serves, per chat (EP §4.3, §5.6.2,
//! §7).
//!
//! A chat resolves Codex as a `codex` process started with its snapshot and
//! working directory would: `CODEX_HOME`, the configuration layers, Quip's
//! `[providers.codex] profile`, the provider and its credential. Only
//! providers on the direct Responses path are served (EP §4.3.4): a bearer
//! key, a gateway or a provider without auth. The catalog comes from
//! `model_catalog_json`, Codex's `models_cache.json` or `codex debug models
//! --bundled`, whose answers, with `codex --version`'s, are kept per binary.

use super::*;
use crate::settings::CodexProviderSettings;
use quip_external_config::{
    CliQuery, ProcessSpawner, SpawnError, SpawnOutput, Spawner,
    codex::{
        self as codex_config,
        catalog::{self, CodexWindow},
        credentials::{self as resolver, CodexConfig, CodexEndpoint, CodexOverrides},
        layers::CodexInput,
        login::LoginState,
        models::{
            self as codex_models, CodexKnobs, CodexListing, ListedModel, ListingInput,
            PROVIDER_MAX_OUTPUT,
        },
        provider::printable,
    },
    command::CommandCredential,
    spawn::{codex_version, find_program},
};
use quip_models::{
    external::http::{HttpPlan, ResponsesEndpoint},
    wire::responses::{ResponsesProvider, ResponsesSettings},
};
use quip_types::ImageTier;
use std::path::Path;
use std::time::SystemTime;

/// The reserved id prefix of Codex models.
pub(crate) const CODEX_PREFIX: &str = "codex/";

/// The shortest stream idle timeout a provider's `stream_idle_timeout_ms`
/// may set.
const MIN_IDLE_TIMEOUT: Duration = Duration::from_secs(1);

/// The most binaries whose answers are kept at once.
const MAX_CACHED_BINARIES: usize = 16;

/// How long a static query's transient failure (a timeout, a failed start
/// or temporary home) is answered from memory before the query runs again.
const RETRY_TRANSIENT_AFTER: Duration = Duration::from_secs(30);

/// One Codex model a chat can select.
pub(crate) struct CodexModel {
    pub(crate) row: ChatModel,
    window: CodexWindow,
    knobs: CodexKnobs,
}

impl CodexModel {
    fn context(&self) -> &ModelContext {
        self.row
            .context
            .as_ref()
            .expect("Codex rows carry their context")
    }

    fn external(&self) -> &ExternalModelInfo {
        self.row
            .external
            .as_ref()
            .expect("Codex rows carry their provider details")
    }

    /// The chat's ceiling on this model: its stored choice, else the
    /// effective window, clamped to the choices (EP §6.4).
    pub(crate) fn ceiling(&self, preferences: &ChatModelPreferences) -> u64 {
        self.context()
            .effective(preferences.context_by_model.get(&self.row.id).copied())
    }

    /// The effort a request sends: the chat's when this model offers it,
    /// else Codex's default for the model, as Codex always sends one.
    pub(crate) fn effort(&self, preferences: &ChatModelPreferences) -> Option<String> {
        preferences
            .effort
            .clone()
            .filter(|effort| self.external().offers_effort(effort))
            .or_else(|| self.knobs.default_effort.clone())
    }

    /// The policy at a ceiling (EP §5.7): Codex's own compaction threshold
    /// at that ceiling, the 128,000-token output figure, and Quip's output
    /// reserve. A route applies the turn's `[context]` settings with
    /// [`CompactionPolicy::with_overrides`].
    pub(crate) fn policy(&self, ceiling: u64) -> Option<CompactionPolicy> {
        CompactionPolicy::for_external(
            ceiling,
            PROVIDER_MAX_OUTPUT,
            codex_models::cli_trigger(&self.window, ceiling),
            ContextOverrides::default(),
        )
        .ok()
    }

    /// The policies at this model's context choices above `ceiling`.
    fn larger_policies(&self, ceiling: u64) -> Vec<CompactionPolicy> {
        self.context()
            .choices
            .iter()
            .filter(|choice| **choice > ceiling)
            .filter_map(|choice| self.policy(*choice))
            .collect()
    }
}

/// A usable Codex provider and the models it lists for one chat.
pub(crate) struct ReadyCodex {
    provider: ResponsesProvider,
    /// The `[auth]` command its bearer runs, on the daemon's cache.
    commands: Vec<CommandCredential>,
    pub(crate) models: Vec<CodexModel>,
    /// The header it fills and where its value comes from, as labels.
    credentials: Vec<CredentialSlot>,
    /// The endpoint's host.
    host: String,
}

/// Whether a chat's Codex configuration is usable.
pub(crate) enum CodexState {
    /// `enabled = "off"` (`codex.disabled`), or `auto` with nothing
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
    Ready(Box<ReadyCodex>),
}

/// What a chat's Codex configuration resolves to.
pub(crate) struct CodexResolution {
    pub(crate) state: CodexState,
    /// Every credential value the configuration holds, whatever the state
    /// and whether or not a request sends it, for the chat's redactor (EP
    /// §10.3).
    credentials: Arc<Credentials>,
    /// The `[providers.codex]` settings it was made under.
    pub(super) settings: CodexProviderSettings,
}

impl CodexResolution {
    fn new(state: CodexState, credentials: Credentials, settings: &CodexProviderSettings) -> Self {
        Self {
            state,
            credentials: Arc::new(credentials),
            settings: settings.clone(),
        }
    }

    pub(crate) fn is_disabled(&self) -> bool {
        matches!(self.state, CodexState::Disabled { .. })
    }

    pub(crate) fn models(&self) -> &[CodexModel] {
        match &self.state {
            CodexState::Ready(ready) => &ready.models,
            CodexState::Disabled { .. } | CodexState::Unavailable { .. } => &[],
        }
    }

    pub(crate) fn model(&self, id: &str) -> Option<&CodexModel> {
        self.models().iter().find(|model| model.row.id == id)
    }

    /// The credential values a chat's redactor removes, with the values its
    /// `[auth]` command printed lately.
    pub(crate) fn credentials(&self) -> Arc<Credentials> {
        match &self.state {
            CodexState::Ready(ready) if !ready.commands.is_empty() => {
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
            provider_id: ExternalProviderId::Codex,
            state: ProviderState::Disabled,
            code: String::new(),
            guidance: String::new(),
            credentials: Vec::new(),
            endpoint: String::new(),
        };
        match &self.state {
            CodexState::Disabled { code, text } => {
                status.code = (*code).to_owned();
                status.guidance = text.clone();
            }
            CodexState::Unavailable { code, text } => {
                status.state = ProviderState::Unavailable;
                status.code = (*code).to_owned();
                status.guidance = text.clone();
            }
            CodexState::Ready(ready) => {
                status.state = ProviderState::Ready;
                status.credentials = ready.credentials.clone();
                status.endpoint = ready.host.clone();
            }
        }
        status
    }

    /// Why a chat whose model is `id` cannot route, when it names a Codex
    /// model this resolution does not serve.
    pub(crate) fn unavailable(&self, id: &str) -> Option<String> {
        if !id.starts_with(CODEX_PREFIX) || self.model(id).is_some() {
            return None;
        }
        Some(match &self.state {
            CodexState::Disabled { code, .. } if *code == CODEX_OFF => {
                "provider_unavailable: codex.disabled. Codex models are off \
                 ([providers.codex] enabled); choose another model in /model."
                    .into()
            }
            // `auto` found nothing usable: say what, not that it is off.
            CodexState::Unavailable { code, text } | CodexState::Disabled { code, text } => {
                format!("provider_unavailable: {code}. {text}")
            }
            CodexState::Ready(_) => "provider_unavailable: codex.model_not_listed. The chat's \
                 Codex model is not listed by this Codex configuration; choose another model in \
                 /model."
                .into(),
        })
    }
}

/// The answers of `codex --version` and `codex debug models --bundled`,
/// kept per binary: its path, size and modification time (EP §5.6.2 item
/// 1, §8.1). Each query runs with a fresh, empty temporary home, so the
/// answer depends on the binary alone. A success and a failure the binary
/// would repeat (an exit status, oversized output, a refused argv) are kept
/// until the binary changes. A transient failure (a timeout, as on a first
/// launch that macOS is still assessing, or a failed start or temporary
/// home) is kept for [`RETRY_TRANSIENT_AFTER`], then the query runs again.
pub(crate) struct CodexStatics {
    answers: Mutex<HashMap<(CliQuery, Binary), Slot>>,
    retry_after: Duration,
}

impl Default for CodexStatics {
    fn default() -> Self {
        Self::retrying_after(RETRY_TRANSIENT_AFTER)
    }
}

impl CodexStatics {
    /// Statics that run a query again `retry_after` after a transient
    /// failure.
    pub(crate) fn retrying_after(retry_after: Duration) -> Self {
        Self {
            answers: Mutex::default(),
            retry_after,
        }
    }
}

/// Where one query's answer for one binary is kept. A run holds its lock
/// until the answer is in.
type Slot = Arc<Mutex<Option<Answer>>>;

/// One query's answer and when it came.
struct Answer {
    result: std::result::Result<SpawnOutput, SpawnError>,
    at: Instant,
}

impl Answer {
    /// Whether it still stands: always, unless it is a transient failure
    /// older than `retry_after`.
    fn stands(&self, retry_after: Duration) -> bool {
        match &self.result {
            Ok(_)
            | Err(
                SpawnError::Failed(_)
                | SpawnError::OutputTooLarge
                | SpawnError::NotAllowed
                | SpawnError::NotFound,
            ) => true,
            Err(SpawnError::TimedOut | SpawnError::Start(_) | SpawnError::TempHome(_)) => {
                self.at.elapsed() < retry_after
            }
        }
    }
}

/// Runs `work`, which may block for seconds, without stalling a Tokio
/// worker: on a multi-thread runtime the worker hands its other tasks to
/// another thread first. Elsewhere it just runs.
pub(crate) fn off_the_worker<T>(work: impl FnOnce() -> T) -> T {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(work)
        }
        _ => work(),
    }
}

/// A program's identity: its path, size and modification time.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Binary {
    path: PathBuf,
    size: u64,
    modified: Option<SystemTime>,
}

impl Binary {
    pub(crate) fn of(path: &Path) -> Option<Self> {
        let metadata = std::fs::metadata(path).ok()?;
        Some(Self {
            path: path.to_owned(),
            size: metadata.len(),
            modified: metadata.modified().ok(),
        })
    }
}

/// A spawner that answers the static Codex queries from [`CodexStatics`]
/// and runs them through `inner` once per binary. Concurrent first calls
/// for the same binary and query wait for one run, and a run or that wait
/// happens off the Tokio worker ([`off_the_worker`]).
pub(crate) struct CachingSpawner<'a> {
    inner: &'a dyn Spawner,
    statics: &'a CodexStatics,
}

impl<'a> CachingSpawner<'a> {
    pub(crate) fn new(inner: &'a dyn Spawner, statics: &'a CodexStatics) -> Self {
        Self { inner, statics }
    }
}

impl Spawner for CachingSpawner<'_> {
    fn run(&self, query: CliQuery, env: &EnvView) -> std::result::Result<SpawnOutput, SpawnError> {
        let program = find_program(query.program(), env).ok_or(SpawnError::NotFound)?;
        let Some(binary) = Binary::of(&program) else {
            return self.inner.run(query, env);
        };
        let key = (query, binary);
        let slot = {
            let mut answers = lock(&self.statics.answers);
            if !answers.contains_key(&key)
                && answers.len() >= MAX_CACHED_BINARIES * CliQuery::ALL.len()
            {
                answers.clear();
            }
            Arc::clone(answers.entry(key).or_default())
        };
        let retry_after = self.statics.retry_after;
        // A standing answer that no run holds is read without leaving the
        // worker.
        if let Ok(answer) = slot.try_lock()
            && let Some(answer) = answer.as_ref().filter(|answer| answer.stands(retry_after))
        {
            return answer.result.clone();
        }
        off_the_worker(|| {
            // The slot stays locked through the run, so a concurrent first
            // call waits for this answer instead of starting its own.
            let mut answer = lock(&slot);
            if let Some(answer) = answer.as_ref().filter(|answer| answer.stands(retry_after)) {
                return answer.result.clone();
            }
            let result = self.inner.run(query, env);
            *answer = Some(Answer {
                result: result.clone(),
                at: Instant::now(),
            });
            result
        })
    }
}

/// The catalog Codex sees for `config` (EP §5.6.2 item 1). `codex
/// --version` runs only when no `model_catalog_json` applies, to match
/// `models_cache.json` against it.
pub(crate) fn load_catalog(
    config: &CodexConfig,
    view: &EnvView,
    spawner: &dyn Spawner,
) -> (catalog::CatalogLoad, Option<String>) {
    let version = if config.view.model_catalog_json().is_some() {
        None
    } else {
        codex_version(spawner, view)
    };
    let load = catalog::load(&config.view, &RealFs, spawner, view, version.as_deref());
    (load, version)
}

/// What a chat lists for a ready endpoint.
pub(crate) fn listing(
    config: &CodexConfig,
    entries: &[catalog::CatalogEntry],
    endpoint: &CodexEndpoint,
    settings: &CodexProviderSettings,
) -> CodexListing {
    codex_models::listing(&ListingInput {
        view: &config.view,
        entries,
        openai: endpoint.is_openai(),
        untested: settings.untested_models,
        extra: &settings.models,
    })
}

/// The `via` label for a provider other than Codex's default: "Codex
/// provider gateway".
fn via(endpoint: &CodexEndpoint) -> Option<String> {
    (endpoint.provider_id != codex_config::provider::DEFAULT_PROVIDER)
        .then(|| format!("Codex provider {}", printable(&endpoint.provider_id)))
}

/// The header the endpoint fills, as labels (EP §6.8): its bearer.
pub(crate) fn codex_slots(endpoint: &CodexEndpoint) -> Vec<CredentialSlot> {
    endpoint
        .bearer
        .iter()
        .map(|credential| CredentialSlot {
            header: "authorization".into(),
            source: credential.variable.clone(),
            layer: credential.layer.clone(),
        })
        .collect()
}

/// One listed model's row and knobs.
pub(crate) fn codex_model(
    config: &CodexConfig,
    model: &ListedModel,
    settings: &CodexProviderSettings,
    endpoint: &CodexEndpoint,
) -> CodexModel {
    let window = model.window(&config.view.window_config());
    let knobs = codex_models::knobs(&config.view, model, settings.reasoning_summary.as_str());
    let name = model.display_name();
    let images = model.accepts_images();
    let efforts = model
        .efforts()
        .into_iter()
        .map(|level| EffortOption {
            label: level.effort.clone(),
            id: level.effort,
            description: level.description,
        })
        .collect();
    let row = ChatModel {
        id: format!("{CODEX_PREFIX}{}", model.slug),
        name: name.clone(),
        provider: ExternalProviderId::Codex.label().into(),
        thinking_levels: Vec::new(),
        context_tokens: window.effective,
        output_tokens: u32::try_from(PROVIDER_MAX_OUTPUT).unwrap_or(u32::MAX),
        images,
        display_id: Some(model.slug.clone()),
        context: Some(ModelContext {
            choices: codex_models::context_choices(&window),
            default: window.effective,
            reason: context_reason(&name, &model.slug, &window),
        }),
        external: Some(ExternalModelInfo {
            provider_id: ExternalProviderId::Codex,
            wire_model: model.slug.clone(),
            api_window: window.context_window,
            efforts,
            default_effort: knobs.default_effort.clone(),
            image_tier: images.then_some(ImageTier::OpenAi),
            billing: endpoint.billing,
            endpoint_label: endpoint.base_url.host.clone(),
            via: via(endpoint),
            untested: model.untested,
        }),
    };
    CodexModel { row, window, knobs }
}

/// The panel's hint for a Codex model's context.
fn context_reason(name: &str, slug: &str, window: &CodexWindow) -> String {
    if window.assumed {
        return format!(
            "Codex's catalog has no context window for {slug}; using {}.",
            short(window.context_window)
        );
    }
    format!(
        "{name} has a {} window, {} of it usable as Codex counts it.",
        short(window.context_window),
        short(window.effective)
    )
}

impl ExternalProviders {
    /// The chat's Codex resolution, from the cache while it is fresh and
    /// was made under the same settings generation. With the provider off
    /// it lists nothing and runs nothing, but still holds the
    /// configuration's credentials for the redactor.
    pub(crate) fn codex(
        &self,
        environment: &ChatEnvironment,
        settings: &ProvidersSettings,
        generation: u64,
    ) -> Arc<CodexResolution> {
        let settings = &settings.codex;
        {
            let mut cache = lock(&self.codex_cache);
            retain_fresh(&mut cache);
            if let Some(cached) = cache.get(&environment.key)
                && cached.generation == generation
                && cached.resolution.settings == *settings
            {
                return Arc::clone(&cached.resolution);
            }
        }
        let resolution = Arc::new(self.resolve_codex(environment, settings));
        let mut cache = lock(&self.codex_cache);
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

    /// Loads Codex's configuration for the chat, even with the provider
    /// off: loading only reads files, and every chat's redactor needs the
    /// credentials they hold (EP §10.3). The catalog, which may run `codex`,
    /// is read only for an enabled, usable provider.
    fn resolve_codex(
        &self,
        environment: &ChatEnvironment,
        settings: &CodexProviderSettings,
    ) -> CodexResolution {
        let view = environment.view();
        let home = match codex_config::home(&view, &RealFs) {
            Ok(home) => home,
            Err(error) => {
                return CodexResolution::new(
                    not_configured_codex(settings, error.reason(), &error.to_string()),
                    Credentials::default(),
                    settings,
                );
            }
        };
        let config = CodexConfig::load(&CodexInput {
            env: &view,
            fs: &RealFs,
            home: &home,
            cwd: &environment.key.cwd,
            platform: Platform::current(),
            profile: settings.profile.as_deref(),
        });
        let mut credentials =
            config.redaction_credentials(&view, settings.credential_env.as_deref());
        let state = if settings.enabled == ProviderEnabled::Off {
            codex_off()
        } else {
            let login = lock(&self.logins)
                .get(&environment.key)
                .and_then(|logins| logins.codex);
            let home = quip_external_config::label(&home.path, &view);
            self.codex_endpoint(
                &config,
                &view,
                settings,
                login.map(|state| (state, home.as_str())),
                &mut credentials,
            )
        };
        CodexResolution::new(state, credentials, settings)
    }

    /// The usable endpoint and models, or why there are none. `login`, the
    /// chat's last Recheck answer with `CODEX_HOME`'s label, narrows a
    /// reason that the provider needs the Codex login, as `quip provider
    /// check codex` narrows it.
    fn codex_endpoint(
        &self,
        config: &CodexConfig,
        view: &EnvView,
        settings: &CodexProviderSettings,
        login: Option<(LoginState, &str)>,
        credentials: &mut Credentials,
    ) -> CodexState {
        let mut resolved = resolver::resolve(
            config,
            view,
            CodexOverrides {
                credential_env: settings.credential_env.as_deref(),
            },
        );
        if let Some((state, home)) = login {
            resolved = resolved.refine(state, home);
        }
        let mut endpoint = match resolved.verdict {
            resolver::Verdict::Ready(endpoint) => endpoint,
            resolver::Verdict::NotConfigured(reason) => {
                return not_configured_codex(settings, reason.code, &reason.text);
            }
            resolver::Verdict::Unsupported(reason) | resolver::Verdict::Refused(reason) => {
                return CodexState::Unavailable {
                    code: reason.code,
                    text: reason.text,
                };
            }
        };
        let spawner = ProcessSpawner::new(std::env::temp_dir());
        let spawner = CachingSpawner::new(&spawner, &self.codex_statics);
        let (catalog, _) = load_catalog(config, view, &spawner);
        let listed = listing(config, &catalog.entries, &endpoint, settings);
        let models: Vec<CodexModel> = listed
            .models
            .iter()
            .map(|model| codex_model(config, model, settings, &endpoint))
            .collect();
        let Some(first) = models.first() else {
            return CodexState::Unavailable {
                code: "codex.no_models",
                text: "Quip found no Codex model it can drive: set model in Codex's config.toml, \
                       or list one in [providers.codex] models."
                    .into(),
            };
        };
        let wire = first.external().wire_model.clone();
        let host = endpoint.base_url.host.clone();
        let slots = codex_slots(&endpoint);
        let idle = endpoint.stream_idle_timeout_ms;
        let mut commands = Vec::new();
        if let Some(bearer) = &mut endpoint.bearer {
            bearer.value.share(&self.commands);
            commands.extend(bearer.value.command().cloned());
        }
        let mut plan = HttpPlan::responses(ResponsesEndpoint::from_codex(*endpoint))
            .with_wait_notice(super::command_wait_notice());
        if let Some(ms) = idle {
            plan = plan.with_idle_timeout(Duration::from_millis(ms).max(MIN_IDLE_TIMEOUT));
        }
        let provider = match ResponsesProvider::from_plan(plan, ResponsesSettings::new(wire)) {
            Ok(provider) => provider,
            Err(error) => {
                return CodexState::Unavailable {
                    code: "codex.client",
                    text: format!(
                        "Quip could not prepare the Codex client ({:?}).",
                        error.kind
                    ),
                };
            }
        };
        credentials.extend(&provider.redaction_credentials());
        let memory = Arc::clone(
            lock(&self.responses_memories)
                .entry(provider.endpoint_key().as_str().to_owned())
                .or_default(),
        );
        CodexState::Ready(Box::new(ReadyCodex {
            provider: provider.with_memory(memory),
            commands,
            models,
            credentials: slots,
            host,
        }))
    }

    /// A chat's route to one of its Codex models, with the settings its
    /// resolution was made under.
    pub(crate) fn route_codex(
        &self,
        environment: &ChatEnvironment,
        session: SessionId,
        resolution: &CodexResolution,
        model: &CodexModel,
        preferences: &ChatModelPreferences,
        overrides: ContextOverrides,
    ) -> Routing {
        let CodexState::Ready(ready) = &resolution.state else {
            return Routing::Blocked(
                resolution
                    .unavailable(&model.row.id)
                    .unwrap_or_else(|| "provider_unavailable: codex".into()),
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
                "the {ceiling}-token context ceiling cannot hold a Codex request"
            ));
        };
        let state = self.chat_state(environment, session);
        let effort = model.effort(preferences);
        // No summary is asked of a request that reasons not at all.
        let summary = model
            .knobs
            .summary
            .clone()
            .filter(|_| effort.as_deref() != Some("none"));
        let responses = ResponsesSettings {
            effort,
            summary,
            verbosity: model.knobs.verbosity.clone(),
            images: model.row.images,
            prompt_cache_key: Some(session.to_string()),
            id: Some(model.row.id.clone()),
            seals: Some(Arc::clone(state.seals())),
            ..ResponsesSettings::new(model.external().wire_model.clone())
        };
        Routing::Ready(Box::new(InferenceRoute {
            provider: ModelProvider::from(ready.provider.with_settings(responses)),
            estimator: Some(Arc::new(ExternalEstimator::new(
                model.row.id.clone(),
                TokenCounter::OpenAiEstimate,
                state,
            ))),
            permit: self.codex_permit(resolution.settings.max_concurrent_requests),
            gate: None,
            reasoning: None,
            context_tokens: None,
            context_limit: None,
            model: Some(model.row.id.clone()),
            policy: Some(policy),
            larger_policies: model
                .larger_policies(ceiling)
                .into_iter()
                .map(|policy| policy.with_overrides(overrides))
                .collect(),
            revoked: Cancellation::new(),
            assignment: Box::new(()),
        }))
    }

    /// Codex's concurrency permit, separate from Claude's and from local
    /// admission.
    fn codex_permit(&self, size: u32) -> Arc<Semaphore> {
        permit(&self.codex_permits, size)
    }
}

/// The code of a Codex provider that is off in settings.
const CODEX_OFF: &str = "codex.disabled";

/// Codex while `[providers.codex] enabled` is `off`.
fn codex_off() -> CodexState {
    CodexState::Disabled {
        code: CODEX_OFF,
        text: "Codex models are off in Quip's settings ([providers.codex] enabled = \"off\")."
            .into(),
    }
}

/// Nothing usable is configured: hidden under `auto` and `off`, unusable
/// under `on`.
fn not_configured_codex(
    settings: &CodexProviderSettings,
    code: &'static str,
    text: &str,
) -> CodexState {
    match settings.enabled {
        ProviderEnabled::Off => codex_off(),
        ProviderEnabled::Auto => CodexState::Disabled {
            code,
            text: text.to_owned(),
        },
        ProviderEnabled::On => CodexState::Unavailable {
            code,
            text: text.to_owned(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_external_config::codex::catalog::CatalogEntry;

    const BEARER: &str = "quip-sentinel-codex-bearer-0001";

    fn gpt(slug: &str, window: u64) -> CatalogEntry {
        CatalogEntry {
            slug: slug.into(),
            display_name: Some(slug.to_uppercase()),
            context_window: Some(window),
            effective_context_window_percent: Some(95),
            visibility: Some("list".into()),
            priority: Some(1),
            supported_in_api: Some(true),
            default_reasoning_level: Some("medium".into()),
            supported_reasoning_levels: ["low", "medium", "high"]
                .into_iter()
                .map(|effort| catalog::ReasoningLevel {
                    effort: effort.into(),
                    description: format!("{effort} effort"),
                })
                .collect(),
            input_modalities: Some(vec!["text".into(), "image".into()]),
            ..CatalogEntry::default()
        }
    }

    /// A chat environment whose CODEX_HOME holds `config` and a catalog.
    fn configured(root: &Path, config: &str, catalog: &[CatalogEntry]) -> ChatEnvironment {
        let home = root.join("codex");
        std::fs::create_dir_all(&home).unwrap();
        let catalog_path = root.join("catalog.json");
        std::fs::write(
            &catalog_path,
            serde_json::json!({ "models": catalog }).to_string(),
        )
        .unwrap();
        std::fs::write(
            home.join("config.toml"),
            format!(
                "model_catalog_json = {:?}\n{config}",
                catalog_path.to_str().unwrap()
            ),
        )
        .unwrap();
        ChatEnvironment::stored(
            EnvironmentId::new(),
            root.to_owned(),
            [
                ("CODEX_HOME", home.to_str().unwrap()),
                ("PATH", "/nonexistent"),
                ("GATEWAY_KEY", BEARER),
            ]
            .into_iter()
            .map(|(name, value)| (OsString::from(name), OsString::from(value)))
            .collect(),
        )
    }

    const GATEWAY: &str = "model = \"gpt-5.5\"\nmodel_provider = \"gateway\"\n\
        [model_providers.gateway]\nname = \"Gateway\"\nbase_url = \"http://127.0.0.1:9/v1\"\n\
        env_key = \"GATEWAY_KEY\"\n";

    fn enabled(enabled: ProviderEnabled) -> ProvidersSettings {
        let mut settings = ProvidersSettings::default();
        settings.codex.enabled = enabled;
        settings
    }

    #[test]
    fn a_gateway_lists_its_model_with_codexs_window_and_policy() {
        let root = tempfile::tempdir().unwrap();
        let environment = configured(root.path(), GATEWAY, &[gpt("gpt-5.5", 272_000)]);
        let providers = ExternalProviders::default();
        let resolution = providers.codex(&environment, &enabled(ProviderEnabled::Auto), 0);
        let CodexState::Ready(ready) = &resolution.state else {
            panic!("expected a ready gateway: {:?}", resolution.status());
        };
        assert_eq!(ready.host, "127.0.0.1");
        assert_eq!(
            ready.credentials,
            [CredentialSlot {
                header: "authorization".into(),
                source: "GATEWAY_KEY".into(),
                layer: "environment".into(),
            }]
        );
        let model = resolution
            .model("codex/gpt-5.5")
            .expect("the gateway's model");
        let row = &model.row;
        assert_eq!(row.provider, "Codex");
        assert_eq!(row.display_id.as_deref(), Some("gpt-5.5"));
        assert_eq!(row.context_tokens, 258_400);
        assert_eq!(row.output_tokens, 128_000);
        assert!(row.images && row.thinking_levels.is_empty());
        let context = row.context.as_ref().unwrap();
        assert_eq!(context.choices, [65_536, 131_072, 258_400]);
        assert_eq!(context.default, 258_400);
        let external = row.external.as_ref().unwrap();
        assert_eq!(external.api_window, 272_000);
        assert_eq!(external.default_effort.as_deref(), Some("medium"));
        assert_eq!(external.efforts[2].description, "high effort");
        assert_eq!(external.image_tier, Some(ImageTier::OpenAi));
        assert_eq!(external.billing, Billing::Unknown);
        assert_eq!(external.via.as_deref(), Some("Codex provider gateway"));
        assert!(!external.untested);
        // EP §5.7's worked numbers.
        let policy = model.policy(258_400).unwrap();
        assert_eq!(policy.output_tokens, 32_300);
        assert_eq!(policy.trigger_tokens(), 226_100);
        assert_eq!(
            model
                .larger_policies(65_536)
                .iter()
                .map(|policy| policy.context_window)
                .collect::<Vec<_>>(),
            [131_072, 258_400]
        );
        // The credential reaches the redactor and no label.
        assert!(
            resolution
                .credentials()
                .names()
                .any(|name| name == "GATEWAY_KEY")
        );
        let status = serde_json::to_string(&resolution.status()).unwrap();
        assert!(!status.contains(BEARER), "{status}");
        assert_eq!(resolution.status().state, ProviderState::Ready);
    }

    #[test]
    fn off_lists_nothing_but_still_redacts_and_auto_hides_an_unconfigured_codex() {
        let root = tempfile::tempdir().unwrap();
        let environment = configured(root.path(), GATEWAY, &[gpt("gpt-5.5", 272_000)]);
        let providers = ExternalProviders::default();
        let off = providers.codex(&environment, &enabled(ProviderEnabled::Off), 0);
        assert!(off.is_disabled() && off.models().is_empty());
        assert!(off.credentials().names().any(|name| name == "GATEWAY_KEY"));
        assert!(
            off.unavailable("codex/gpt-5.5")
                .unwrap()
                .starts_with("provider_unavailable: codex.disabled.")
        );
        assert_eq!(off.unavailable("claude/claude-opus-5-5"), None);

        // Codex's default provider without a credential needs the Codex
        // login: hidden under auto, unavailable under on.
        let bare = configured(root.path(), "", &[gpt("gpt-5.5", 272_000)]);
        let auto = providers.codex(&bare, &enabled(ProviderEnabled::Auto), 0);
        assert!(auto.is_disabled());
        // A chat still on a Codex model says what auto found missing, not
        // that Codex is off.
        let reason = auto.unavailable("codex/gpt-5.5").unwrap();
        assert!(
            reason.starts_with("provider_unavailable: codex.needs_codex_login. The Codex provider"),
            "{reason}"
        );
        assert!(!reason.contains("off"), "{reason}");
        let on = providers.codex(&bare, &enabled(ProviderEnabled::On), 1);
        let status = on.status();
        assert_eq!(status.state, ProviderState::Unavailable);
        assert_eq!(status.code, "codex.needs_codex_login");
    }

    #[test]
    fn code_mode_models_are_listed_only_as_untested() {
        let root = tempfile::tempdir().unwrap();
        let mut lite = gpt("gpt-lite", 272_000);
        lite.use_responses_lite = Some(true);
        lite.tool_mode = Some(catalog::CODE_MODE_ONLY.into());
        let environment = configured(
            root.path(),
            "model_provider = \"gateway\"\n[model_providers.gateway]\nname = \"OpenAI\"\n\
             base_url = \"http://127.0.0.1:9/v1\"\nenv_key = \"GATEWAY_KEY\"\n",
            &[lite, gpt("gpt-5.5", 272_000)],
        );
        let providers = ExternalProviders::default();
        let hidden = providers.codex(&environment, &enabled(ProviderEnabled::On), 0);
        let ids: Vec<&str> = hidden
            .models()
            .iter()
            .map(|model| model.row.id.as_str())
            .collect();
        assert_eq!(ids, ["codex/gpt-5.5"]);
        let mut settings = enabled(ProviderEnabled::On);
        settings.codex.untested_models = true;
        let shown = providers.codex(&environment, &settings, 1);
        let lite = shown
            .model("codex/gpt-lite")
            .expect("listed when asked for");
        assert!(lite.row.external.as_ref().unwrap().untested);
    }

    /// A `codex` file on the returned `PATH`, which nothing runs: the
    /// spawners under test answer for it.
    fn fake_codex(root: &Path) -> (PathBuf, EnvView) {
        let bin = root.join("bin");
        std::fs::create_dir(&bin).unwrap();
        let program = bin.join("codex");
        std::fs::write(&program, "#!/bin/sh\nexit 1\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let env = EnvView::from_vars([("PATH", bin.to_str().unwrap())]);
        (program, env)
    }

    fn output() -> SpawnOutput {
        SpawnOutput {
            stdout: b"codex-cli 0.175.0\n".to_vec(),
        }
    }

    /// Counts runs and answers with `answer`, after `delay`.
    struct Counting {
        runs: std::sync::atomic::AtomicUsize,
        answer: std::result::Result<SpawnOutput, SpawnError>,
        delay: Duration,
    }

    impl Counting {
        fn new(answer: std::result::Result<SpawnOutput, SpawnError>) -> Self {
            Self {
                runs: Default::default(),
                answer,
                delay: Duration::ZERO,
            }
        }

        fn runs(&self) -> usize {
            self.runs.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl Spawner for Counting {
        fn run(&self, _: CliQuery, _: &EnvView) -> std::result::Result<SpawnOutput, SpawnError> {
            self.runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::thread::sleep(self.delay);
            self.answer.clone()
        }
    }

    #[test]
    fn the_static_queries_run_once_per_binary() {
        let root = tempfile::tempdir().unwrap();
        let (program, env) = fake_codex(root.path());
        let counting = Counting::new(Err(SpawnError::NotAllowed));
        let statics = CodexStatics::default();
        let spawner = CachingSpawner::new(&counting, &statics);
        for _ in 0..3 {
            assert_eq!(
                spawner.run(CliQuery::CodexVersion, &env),
                Err(SpawnError::NotAllowed)
            );
        }
        assert_eq!(counting.runs(), 1);
        spawner.run(CliQuery::CodexBundledModels, &env).ok();
        assert_eq!(counting.runs(), 2);
        // A changed binary is asked again.
        std::fs::write(&program, "#!/bin/sh\necho changed\nexit 1\n").unwrap();
        spawner.run(CliQuery::CodexVersion, &env).ok();
        assert_eq!(counting.runs(), 3);
        // No binary, no run.
        let none = EnvView::from_vars([("PATH", "/nonexistent")]);
        assert_eq!(
            spawner.run(CliQuery::CodexVersion, &none),
            Err(SpawnError::NotFound)
        );
        assert_eq!(counting.runs(), 3);
    }

    #[test]
    fn only_lasting_answers_are_kept_and_a_transient_failure_runs_again() {
        let root = tempfile::tempdir().unwrap();
        let (_, env) = fake_codex(root.path());
        // A success, an exit status and oversized output stand for the
        // binary's life, whatever the retry delay.
        for answer in [
            Ok(output()),
            Err(SpawnError::Failed(Some(2))),
            Err(SpawnError::OutputTooLarge),
        ] {
            let counting = Counting::new(answer.clone());
            let statics = CodexStatics::retrying_after(Duration::ZERO);
            let spawner = CachingSpawner::new(&counting, &statics);
            for _ in 0..3 {
                assert_eq!(spawner.run(CliQuery::CodexVersion, &env), answer);
            }
            assert_eq!(counting.runs(), 1, "{answer:?}");
        }
        // A timeout, a failed start or temporary home is answered from
        // memory only until the retry delay passes.
        for answer in [
            SpawnError::TimedOut,
            SpawnError::Start(std::io::ErrorKind::Other),
            SpawnError::TempHome(std::io::ErrorKind::PermissionDenied),
        ] {
            let counting = Counting::new(Err(answer));
            let statics = CodexStatics::retrying_after(Duration::ZERO);
            let spawner = CachingSpawner::new(&counting, &statics);
            for _ in 0..3 {
                assert_eq!(spawner.run(CliQuery::CodexVersion, &env), Err(answer));
            }
            assert_eq!(counting.runs(), 3, "{answer:?}");
            let counting = Counting::new(Err(answer));
            let statics = CodexStatics::default();
            let spawner = CachingSpawner::new(&counting, &statics);
            for _ in 0..3 {
                spawner.run(CliQuery::CodexVersion, &env).ok();
            }
            assert_eq!(counting.runs(), 1, "{answer:?}");
        }
    }

    #[test]
    fn concurrent_first_calls_for_a_binary_share_one_run() {
        let root = tempfile::tempdir().unwrap();
        let (_, env) = fake_codex(root.path());
        let counting = Counting {
            delay: Duration::from_millis(200),
            ..Counting::new(Ok(output()))
        };
        let statics = CodexStatics::default();
        let barrier = std::sync::Barrier::new(4);
        std::thread::scope(|scope| {
            let calls: Vec<_> = (0..4)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        CachingSpawner::new(&counting, &statics)
                            .run(CliQuery::CodexBundledModels, &env)
                    })
                })
                .collect();
            for call in calls {
                assert_eq!(call.join().unwrap(), Ok(output()));
            }
        });
        assert_eq!(counting.runs(), 1);
    }

    #[test]
    fn a_static_query_leaves_the_runtime_worker_free_while_it_runs() {
        use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
        /// Runs until another task on the runtime sets `released`, or gives
        /// up after five seconds.
        struct Waiting {
            started: Arc<AtomicBool>,
            released: Arc<AtomicBool>,
        }
        impl Spawner for Waiting {
            fn run(
                &self,
                _: CliQuery,
                _: &EnvView,
            ) -> std::result::Result<SpawnOutput, SpawnError> {
                self.started.store(true, SeqCst);
                let deadline = Instant::now() + Duration::from_secs(5);
                while !self.released.load(SeqCst) {
                    if Instant::now() > deadline {
                        return Err(SpawnError::TimedOut);
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Ok(output())
            }
        }
        let root = tempfile::tempdir().unwrap();
        let (_, env) = fake_codex(root.path());
        let (started, released) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        // One worker: if the query held it, the releasing task could not run.
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .build()
            .unwrap();
        let answer = runtime.block_on(async {
            let query = tokio::spawn({
                let waiting = Waiting {
                    started: Arc::clone(&started),
                    released: Arc::clone(&released),
                };
                async move {
                    let statics = CodexStatics::default();
                    CachingSpawner::new(&waiting, &statics).run(CliQuery::CodexVersion, &env)
                }
            });
            while !started.load(SeqCst) {
                std::thread::sleep(Duration::from_millis(1));
            }
            let release = Arc::clone(&released);
            tokio::spawn(async move { release.store(true, SeqCst) })
                .await
                .unwrap();
            query.await.unwrap()
        });
        assert_eq!(answer, Ok(output()));
    }
}
