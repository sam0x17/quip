//! Models the user's Codex configuration serves, per chat (EP §4.3, §5.6.2,
//! §7).
//!
//! A chat resolves Codex as a `codex` process started with its snapshot and
//! working directory would: `CODEX_HOME`, the configuration layers, Quip's
//! `[providers.codex] profile`, the provider and its credential. Only
//! the models that need Codex's wire format take the companion pipe on
//! an eligible direct gateway. The catalog comes from
//! `model_catalog_json`, Codex's `models_cache.json` or `codex debug models
//! --bundled`, whose answers, with `codex --version`'s, are kept per binary.

use super::codex_pipe::{
    Login, PIPE_LABEL, Selection, first_use_notice, hidden_failure, login_label,
};
use super::*;
use crate::settings::{CodexProviderSettings, ServiceTierSetting};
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
        transport::{PipeHint, PipeKind, TransportChoice},
    },
    command::CommandCredential,
    spawn::{codex_version, find_program},
};
use quip_models::{
    external::http::{EndpointKey, Family, HttpPlan, ResponsesEndpoint},
    vision::ImageTokenProfile,
    wire::{
        codex_pipe::{
            CatalogFile, CodexPipe, CodexPipeProvider, CodexPipeSettings as PipeRouteSettings,
            PipeError, PureCatalog, ServiceTier, SweepReport,
        },
        responses::{ResponsesProvider, ResponsesSettings},
    },
};
use quip_types::{ImageTier, PlanUsage, ProviderTransport};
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
    /// On a direct gateway, a model needing Codex's request shape has its
    /// own route, shared with the other such models on this gateway.
    companion: Option<Arc<CodexTransport>>,
}

impl CodexModel {
    fn transport<'a>(&'a self, ready: &'a ReadyCodex) -> &'a CodexTransport {
        self.companion.as_deref().unwrap_or(&ready.transport)
    }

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

/// How a ready Codex provider's requests go out.
enum CodexTransport {
    /// The Responses API with the resolved credential.
    Direct(ResponsesProvider),
    /// The user's Codex daemon, with Codex's login (CP).
    Pipe(PipeRoute),
}

/// What a chat's routes through the Codex pipe share.
struct PipeRoute {
    pipe: Arc<CodexPipe>,
    kind: PipeKind,
    /// The Codex provider id EP resolved.
    provider_id: String,
    gateway: Option<EndpointKey>,
    /// The pure catalog every thread gets (CP §4.4).
    catalog: CatalogFile,
    /// The MCP servers the user's Codex configuration defines, turned off
    /// per thread.
    disabled_mcp_servers: Vec<String>,
    /// `CODEX_HOME`'s label, for the notice.
    home_label: String,
    /// The chat's `PATH`, which calibration looks for `codex` on.
    codex_path: Option<std::ffi::OsString>,
}

/// A usable Codex provider and the models it lists for one chat.
pub(crate) struct ReadyCodex {
    transport: CodexTransport,
    /// The `[auth]` command its bearer runs, on the daemon's cache.
    commands: Vec<CommandCredential>,
    pub(crate) models: Vec<CodexModel>,
    /// The provider default can differ from the first row in the picker.
    pub(crate) default_model: Option<String>,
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
    /// What the Codex pipe has to do with it.
    pipe: PipeFacts,
    /// Made while `codex --version` or `codex debug models --bundled` was
    /// still running ([`super::profile::RESOLVE_WAIT`]): the next look
    /// resolves again without waiting, and a request for a Codex model
    /// waits for it.
    pending: bool,
}

/// The Codex pipe's part in a resolution (CP §3).
#[derive(Default)]
struct PipeFacts {
    /// The kind the transport rule chose the pipe for, ready or blocked.
    kind: Option<PipeKind>,
    /// The pipe, whose plan usage the status shows.
    pipe: Option<Arc<CodexPipe>>,
    /// The login must be read through the pipe before the transport is
    /// known. The models are listed meanwhile as a ChatGPT login lists
    /// them, without connecting; the chat's next request for one of them
    /// reads the login, and its route carries the one-time notice.
    login_pending: bool,
    /// `CODEX_HOME`'s label.
    home_label: String,
    /// The plan of the login the pipe read.
    plan: Option<String>,
    /// A failed companion never disables ordinary Responses models.
    omitted: Vec<String>,
    problem: Option<String>,
}

impl CodexResolution {
    fn new(state: CodexState, credentials: Credentials, settings: &CodexProviderSettings) -> Self {
        Self {
            state,
            credentials: Arc::new(credentials),
            settings: settings.clone(),
            pipe: PipeFacts::default(),
            pending: false,
        }
    }

    /// The pipe whose login read this resolution waits on.
    fn pending_login(&self) -> Option<(Arc<CodexPipe>, String)> {
        let facts = &self.pipe;
        facts
            .login_pending
            .then(|| {
                facts
                    .pipe
                    .clone()
                    .map(|pipe| (pipe, facts.home_label.clone()))
            })
            .flatten()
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

    /// Match the selected transport without opening a thread or reading a
    /// login. A provisional listing can change when the login is read.
    pub(in crate::execution) fn review_image_profile(
        &self,
        model: &CodexModel,
    ) -> Option<ImageTokenProfile> {
        let CodexState::Ready(ready) = &self.state else {
            return None;
        };
        if self.pipe.login_pending {
            return None;
        }
        Some(match model.transport(ready) {
            CodexTransport::Direct(_) => ImageTokenProfile::OpenAiResponses,
            CodexTransport::Pipe(route) => route
                .catalog
                .image_detail(&model.external().wire_model)
                .token_profile(),
        })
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
            transport: None,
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
        if self.pipe.login_pending && status.state == ProviderState::Ready {
            status.transport = Some(ProviderTransport {
                transport: "codex-pipe".into(),
                kind: PENDING_KIND.into(),
                login: PENDING_LOGIN.into(),
                plan_usage: None,
            });
        } else if let Some(kind) = self.pipe.kind {
            status.transport = Some(ProviderTransport {
                transport: "codex-pipe".into(),
                kind: kind.key().into(),
                login: login_label(kind, self.pipe.plan.as_deref()),
                plan_usage: self
                    .pipe
                    .pipe
                    .as_ref()
                    .and_then(|pipe| pipe.plan_usage())
                    .map(|usage| PlanUsage {
                        primary_percent: usage.primary_percent,
                        secondary_percent: usage.secondary_percent,
                    }),
            });
        }
        status
    }

    /// Why a chat whose model is `id` cannot route, when it names a Codex
    /// model this resolution does not serve.
    pub(crate) fn unavailable(&self, id: &str) -> Option<String> {
        if !id.starts_with(CODEX_PREFIX) || self.model(id).is_some() {
            return None;
        }
        if let Some(problem) = &self.pipe.problem
            && self
                .pipe
                .omitted
                .iter()
                .any(|slug| id.strip_prefix(CODEX_PREFIX) == Some(slug.as_str()))
        {
            return Some(format!("provider_unavailable: {problem}"));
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

/// Where one query's answer for one binary is kept, and whether a run for
/// it is under way.
type Slot = Arc<SlotCell>;

#[derive(Default)]
struct SlotCell {
    state: Mutex<SlotState>,
    finished: std::sync::Condvar,
}

#[derive(Default)]
struct SlotState {
    answer: Option<Answer>,
    running: bool,
    /// Runs finished, so a waiter knows its run ended even when the answer
    /// it left no longer stands.
    runs: u64,
}

impl SlotCell {
    /// Keeps a run's `result` and wakes its waiters.
    fn finish(&self, result: std::result::Result<SpawnOutput, SpawnError>) {
        let mut state = lock(&self.state);
        state.answer = Some(Answer {
            result,
            at: Instant::now(),
        });
        state.running = false;
        state.runs += 1;
        self.finished.notify_all();
    }
}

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

/// A spawner that answers the static queries (`codex --version`, `codex
/// debug models --bundled`, `claude --version`) from [`CodexStatics`] and
/// runs them through its inner spawner once per binary. Concurrent first
/// calls for the same binary and query wait for one run, and a run or that
/// wait happens off the Tokio worker ([`off_the_worker`]). A bounded one
/// ([`Self::bounded`]) runs a query on its own thread and waits for it at
/// most its wait: a listing never stalls on a slow CLI. A query still
/// running then fails with [`SpawnError::TimedOut`], which is not kept,
/// and [`Self::pending`] says so; the run's answer is there for the next
/// look.
pub(crate) struct CachingSpawner<'a> {
    inner: Inner<'a>,
    statics: &'a CodexStatics,
    pending: std::sync::atomic::AtomicBool,
}

enum Inner<'a> {
    Borrowed(&'a dyn Spawner),
    Shared {
        spawner: super::profile::SharedSpawner,
        /// When the spawner's wait runs out, for all its queries together.
        deadline: Option<Instant>,
    },
}

impl<'a> CachingSpawner<'a> {
    pub(crate) fn new(inner: &'a dyn Spawner, statics: &'a CodexStatics) -> Self {
        Self {
            inner: Inner::Borrowed(inner),
            statics,
            pending: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// A spawner whose runs wait at most `wait` from now, all of them
    /// together (`None`: as long as they take).
    pub(crate) fn bounded(
        spawner: super::profile::SharedSpawner,
        statics: &'a CodexStatics,
        wait: Option<Duration>,
    ) -> Self {
        Self {
            inner: Inner::Shared {
                spawner,
                deadline: wait.map(|wait| Instant::now() + wait),
            },
            statics,
            pending: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Whether a query was still running when its wait ran out.
    pub(crate) fn pending(&self) -> bool {
        self.pending.load(std::sync::atomic::Ordering::Acquire)
    }

    fn run_inner(
        &self,
        query: CliQuery,
        env: &EnvView,
    ) -> std::result::Result<SpawnOutput, SpawnError> {
        match &self.inner {
            Inner::Borrowed(inner) => inner.run(query, env),
            Inner::Shared { spawner, .. } => spawner.run(query, env),
        }
    }
}

impl Spawner for CachingSpawner<'_> {
    fn run(&self, query: CliQuery, env: &EnvView) -> std::result::Result<SpawnOutput, SpawnError> {
        let program = find_program(query.program(), env).ok_or(SpawnError::NotFound)?;
        let Some(binary) = Binary::of(&program) else {
            return self.run_inner(query, env);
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
        let mut state = lock(&slot.state);
        // A standing answer is read without leaving the worker.
        if let Some(answer) = state
            .answer
            .as_ref()
            .filter(|answer| answer.stands(retry_after))
        {
            return answer.result.clone();
        }
        let seen = state.runs;
        let wait = match &self.inner {
            Inner::Shared {
                spawner,
                deadline: Some(deadline),
            } => {
                if !state.running {
                    state.running = true;
                    let run = {
                        let slot = Arc::clone(&slot);
                        let spawner = Arc::clone(spawner);
                        let env = env.clone();
                        move || slot.finish(spawner.run(query, &env))
                    };
                    if let Err(error) = std::thread::Builder::new()
                        .name("quip-cli-query".into())
                        .spawn(run)
                    {
                        state.running = false;
                        return Err(SpawnError::Start(error.kind()));
                    }
                }
                Some(*deadline)
            }
            _ if !state.running => {
                // This call runs the query; a concurrent first call waits
                // for its answer instead of starting its own.
                state.running = true;
                drop(state);
                let result = off_the_worker(|| self.run_inner(query, env));
                slot.finish(result.clone());
                return result;
            }
            _ => None,
        };
        off_the_worker(|| {
            while state.runs == seen {
                state = match wait {
                    None => slot
                        .finished
                        .wait(state)
                        .unwrap_or_else(std::sync::PoisonError::into_inner),
                    Some(deadline) => {
                        let left = deadline.saturating_duration_since(Instant::now());
                        if left.is_zero() {
                            self.pending
                                .store(true, std::sync::atomic::Ordering::Release);
                            return Err(SpawnError::TimedOut);
                        }
                        slot.finished
                            .wait_timeout(state, left)
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .0
                    }
                };
            }
            state
                .answer
                .as_ref()
                .map_or(Err(SpawnError::TimedOut), |answer| answer.result.clone())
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

/// How a chat's Codex requests go out, for its listing (EP §5.3.4, CP
/// §4.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ListingPath {
    /// The Responses API; `openai` for OpenAI's API.
    Direct { openai: bool },
    /// A GPT gateway with a trusted daemon for Lite and code-only entries.
    Gateway {
        openai: bool,
        problem: Option<&'static str>,
    },
    /// The Codex pipe, which drives every catalog model; `chatgpt` for a
    /// ChatGPT login, which serves the models the API doesn't.
    Pipe { openai: bool, chatgpt: bool },
}

impl ListingPath {
    /// The daemon reads the provider from its own configuration. It cannot
    /// apply a Quip-only credential override or profile. Check the socket
    /// only after establishing that the catalog has a reason to use it.
    pub(crate) fn direct(
        config: &CodexConfig,
        entries: &[catalog::CatalogEntry],
        settings: &CodexProviderSettings,
        endpoint: &CodexEndpoint,
        presence: impl FnOnce() -> quip_models::wire::codex_pipe::DaemonPresence,
    ) -> Self {
        let openai = endpoint.is_openai();
        if settings.transport == crate::settings::CodexTransportSetting::Auto
            && settings.pipe.enabled
            && config.shared_gateway(endpoint)
            && settings.credential_env.is_none()
            && codex_models::gpt_gateway(&config.view, entries)
            && quip_models::wire::codex_pipe::addressable(&endpoint.provider_id)
            && entries.iter().any(|entry| {
                !entry.is_drivable()
                    && entry.is_listed()
                    && entry.in_api()
                    && (openai || entry.slug.starts_with("gpt-"))
            })
        {
            use quip_models::wire::codex_pipe::DaemonPresence;
            let problem = match presence() {
                DaemonPresence::Running => None,
                DaemonPresence::NotRunning => Some(
                    "codex.pipe_daemon_not_running. Start the Codex daemon for this home with `codex app-server daemon start`.",
                ),
                DaemonPresence::Untrusted(_) => Some(
                    "codex.pipe_socket_untrusted. Quip cannot verify the Codex daemon socket for this home.",
                ),
            };
            Self::Gateway { openai, problem }
        } else {
            Self::Direct { openai }
        }
    }

    pub(crate) fn needs_pipe(self, model: &ListedModel) -> bool {
        matches!(self, Self::Gateway { problem: None, .. })
            && model
                .entry
                .as_ref()
                .is_some_and(|entry| !entry.is_drivable())
    }
}

/// What a chat lists for a ready provider.
pub(crate) fn listing(
    config: &CodexConfig,
    entries: &[catalog::CatalogEntry],
    path: ListingPath,
    settings: &CodexProviderSettings,
) -> CodexListing {
    let (openai, pipe, chatgpt) = match path {
        ListingPath::Direct { openai } | ListingPath::Gateway { openai, .. } => {
            (openai, false, false)
        }
        ListingPath::Pipe { openai, chatgpt } => (openai, true, chatgpt),
    };
    codex_models::listing_with_gateway(
        &ListingInput {
            view: &config.view,
            entries,
            openai,
            untested: settings.untested_models,
            extra: &settings.models,
            pipe,
            chatgpt,
        },
        matches!(path, ListingPath::Gateway { problem: None, .. }),
    )
}

/// The `via` label for a provider other than Codex's default: "Codex
/// provider gateway".
fn via(provider_id: &str) -> Option<String> {
    (provider_id != codex_config::provider::DEFAULT_PROVIDER)
        .then(|| format!("Codex provider {}", printable(provider_id)))
}

/// Where a Codex row's requests go, as its labels.
pub(crate) struct RowLabels {
    billing: Billing,
    endpoint_label: String,
    via: Option<String>,
}

impl RowLabels {
    pub(crate) fn direct(endpoint: &CodexEndpoint) -> Self {
        Self {
            billing: endpoint.billing,
            endpoint_label: endpoint.base_url.host.clone(),
            via: via(&endpoint.provider_id),
        }
    }

    /// A companion must retain the gateway's destination and billing for
    /// saved child routes and approval prompts. Never include a URL path.
    pub(crate) fn gateway(&self, port: Option<u16>) -> Self {
        let host = &self.endpoint_label;
        let endpoint_label = match port {
            Some(port) => format!("{PIPE_LABEL} ({host}:{port})"),
            None => format!("{PIPE_LABEL} ({host})"),
        };
        Self {
            billing: self.billing,
            endpoint_label,
            via: self.via.clone(),
        }
    }

    /// Through the Codex pipe: an API key in Codex's store bills per
    /// token; a plan's billing Quip can't see.
    pub(crate) fn pipe(kind: PipeKind, provider_id: &str) -> Self {
        Self {
            billing: match kind {
                PipeKind::ApiKeyLogin => Billing::Metered,
                PipeKind::Chatgpt | PipeKind::TokenLogin | PipeKind::Forced => Billing::Unknown,
            },
            endpoint_label: PIPE_LABEL.into(),
            via: via(provider_id),
        }
    }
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
    labels: &RowLabels,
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
            billing: labels.billing,
            endpoint_label: labels.endpoint_label.clone(),
            via: labels.via.clone(),
            untested: model.untested,
        }),
        local: None,
    };
    CodexModel {
        row,
        window,
        knobs,
        companion: None,
    }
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
        self.codex_within(
            environment,
            settings,
            generation,
            Some(super::profile::RESOLVE_WAIT),
        )
    }

    /// [`Self::codex`], waiting at most `wait` for a static `codex` query;
    /// `None` waits for it.
    fn codex_within(
        &self,
        environment: &ChatEnvironment,
        settings: &ProvidersSettings,
        generation: u64,
        mut wait: Option<Duration>,
    ) -> Arc<CodexResolution> {
        let settings = &settings.codex;
        {
            let mut cache = lock(&self.codex_cache);
            retain_fresh(&mut cache);
            if let Some(cached) = cache.get(&environment.key)
                && cached.generation == generation
                && cached.resolution.settings == *settings
            {
                if !cached.resolution.pending {
                    return Arc::clone(&cached.resolution);
                }
                // The run is under way: look again without waiting.
                wait = wait.map(|_| Duration::ZERO);
            }
        }
        let resolution = Arc::new(self.resolve_codex(environment, settings, wait));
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
        wait: Option<Duration>,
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
        let mut facts = PipeFacts {
            home_label: quip_external_config::label(&home.path, &view)
                .as_str()
                .to_owned(),
            ..PipeFacts::default()
        };
        let state = if settings.enabled == ProviderEnabled::Off {
            codex_off()
        } else {
            let login = lock(&self.logins)
                .get(&environment.key)
                .and_then(|logins| logins.codex);
            self.codex_endpoint(
                &config,
                &view,
                settings,
                login,
                &home.path,
                &mut credentials,
                &mut facts,
                wait,
            )
        };
        let pending = state.is_checking();
        let mut resolution = CodexResolution::new(state, credentials, settings);
        resolution.pipe = facts;
        resolution.pending = pending;
        resolution
    }

    /// The usable endpoint and models, or why there are none. `login`, the
    /// chat's last Recheck answer, narrows a reason that the provider needs
    /// the Codex login, as `quip provider check codex` narrows it; the
    /// transport rule (CP §3.1) then picks the direct path or the Codex
    /// pipe, refining that reason through the pipe when the daemon runs.
    #[allow(clippy::too_many_arguments)]
    fn codex_endpoint(
        &self,
        config: &CodexConfig,
        view: &EnvView,
        settings: &CodexProviderSettings,
        login: Option<LoginState>,
        home: &Path,
        credentials: &mut Credentials,
        facts: &mut PipeFacts,
        wait: Option<Duration>,
    ) -> CodexState {
        let home_label = facts.home_label.clone();
        let mut resolved = resolver::resolve(
            config,
            view,
            CodexOverrides {
                credential_env: settings.credential_env.as_deref(),
            },
        );
        if let Some(state) = login {
            resolved = resolved.refine(state, &home_label);
        }
        let presence = || self.pipes.presence(home);
        let mut selection = Selection::new(resolved, settings, presence);
        if selection.choice == TransportChoice::Refine {
            let Some(pipe) = self.pipes.pipe(home, &settings.pipe) else {
                return verdict_state(settings, &selection.resolved.verdict, None);
            };
            match self.pipes.login(&pipe) {
                Login::Read(answer) => {
                    selection = selection.refined(answer.as_ref(), &home_label, settings, presence);
                }
                Login::Failed { code, text } => {
                    return if hidden_failure(code) {
                        not_configured_codex(settings, code, &text)
                    } else {
                        CodexState::Unavailable { code, text }
                    };
                }
                Login::Pending => {
                    // Listing never connects to the daemon (CP §3.1, §3.4):
                    // Codex's models are listed as a ChatGPT login lists
                    // them, and the first request for one reads the login.
                    facts.login_pending = true;
                    let provider_id = selection.resolved.provider.id.clone();
                    return self.pipe_endpoint(
                        config,
                        view,
                        settings,
                        home,
                        &provider_id,
                        PipeKind::Chatgpt,
                        facts,
                        wait,
                    );
                }
            }
        }
        facts.plan = selection.plan.clone();
        match selection.choice {
            TransportChoice::Direct => {}
            TransportChoice::Pipe { kind } => {
                facts.kind = Some(kind);
                let provider_id = selection.resolved.provider.id.clone();
                return self.pipe_endpoint(
                    config,
                    view,
                    settings,
                    home,
                    &provider_id,
                    kind,
                    facts,
                    wait,
                );
            }
            TransportChoice::Blocked { block } => {
                let (code, text) = selection.blocked(block, &home_label);
                return if block.not_configured() {
                    not_configured_codex(settings, code, &text)
                } else {
                    CodexState::Unavailable { code, text }
                };
            }
            TransportChoice::Guidance { hint } => {
                return verdict_state(settings, &selection.resolved.verdict, hint);
            }
            TransportChoice::Refine => {
                return verdict_state(settings, &selection.resolved.verdict, None);
            }
        }
        let mut endpoint = match selection.resolved.verdict {
            resolver::Verdict::Ready(endpoint) => endpoint,
            verdict => return verdict_state(settings, &verdict, None),
        };
        let spawner = CachingSpawner::bounded(
            Arc::new(ProcessSpawner::new(std::env::temp_dir())),
            &self.codex_statics,
            wait,
        );
        let (catalog, _) = load_catalog(config, view, &spawner);
        if spawner.pending() {
            return checking_codex(settings);
        }
        let path = ListingPath::direct(config, &catalog.entries, settings, &endpoint, presence);
        let mut listed = listing(config, &catalog.entries, path, settings);
        let slugs: Vec<_> = listed
            .models
            .iter()
            .filter(|model| path.needs_pipe(model))
            .map(|model| model.slug.as_str())
            .collect();
        let companion = if slugs.is_empty() {
            if let ListingPath::Gateway {
                problem: Some(reason),
                ..
            } = path
            {
                facts.problem = Some(reason.to_owned());
            }
            None
        } else {
            match self.gateway_route(
                config, view, settings, &endpoint, home, home_label, &catalog, &slugs,
            ) {
                Ok(route) => Some(Arc::new(CodexTransport::Pipe(route))),
                Err(reason) => {
                    facts.problem = Some(reason);
                    // Recompute the default as well as the remaining rows.
                    listed = listing(
                        config,
                        &catalog.entries,
                        ListingPath::Direct {
                            openai: endpoint.is_openai(),
                        },
                        settings,
                    );
                    None
                }
            }
        };
        if let Some(problem) = &facts.problem {
            facts.omitted.clone_from(&listed.not_drivable);
            if listed.models.is_empty() {
                return CodexState::Unavailable {
                    code: "codex.gateway_pipe",
                    text: problem.clone(),
                };
            }
        }
        let labels = RowLabels::direct(&endpoint);
        let pipe_labels = labels.gateway(endpoint.base_url.port);
        let models: Vec<CodexModel> = listed
            .models
            .iter()
            .map(|model| {
                if path.needs_pipe(model)
                    && let Some(route) = &companion
                {
                    let mut row = codex_model(config, model, settings, &pipe_labels);
                    row.companion = Some(Arc::clone(route));
                    row
                } else {
                    codex_model(config, model, settings, &labels)
                }
            })
            .collect();
        let Some(first) = models
            .iter()
            .find(|model| model.companion.is_none())
            .or_else(|| models.first())
        else {
            return no_models();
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
            transport: CodexTransport::Direct(provider.with_memory(memory)),
            commands,
            default_model: listed.default.map(|slug| format!("{CODEX_PREFIX}{slug}")),
            models,
            credentials: slots,
            host,
        }))
    }

    /// Prepare only the entries which cannot use ordinary Responses.
    #[allow(clippy::too_many_arguments)]
    fn gateway_route(
        &self,
        config: &CodexConfig,
        view: &EnvView,
        settings: &CodexProviderSettings,
        endpoint: &CodexEndpoint,
        home: &Path,
        home_label: String,
        catalog: &catalog::CatalogLoad,
        slugs: &[&str],
    ) -> std::result::Result<PipeRoute, String> {
        let unavailable = "codex.pipe_unavailable. Quip has no state directory for the Codex pipe.";
        let state = self.pipes.state().ok_or(unavailable)?;
        let pipe = self.pipes.pipe(home, &settings.pipe).ok_or(unavailable)?;
        if let Some((code, text)) = pipe.standing_refusal() {
            return Err(format!("{code}. {text}"));
        }
        let catalog = PureCatalog::build(catalog.bytes.as_slice(), slugs)
            .map_err(|_| "codex.pipe_catalog. Quip could not prepare the gateway models.")?
            .write(&state.join("catalog"))
            .map_err(|_| "codex.pipe_catalog. Quip could not save the gateway catalog in its state directory.")?;
        Ok(PipeRoute {
            pipe,
            kind: PipeKind::Forced,
            provider_id: endpoint.provider_id.clone(),
            gateway: Some(EndpointKey::new(
                Family::OpenAiResponses,
                &endpoint.base_url,
            )),
            catalog,
            disabled_mcp_servers: config.view.mcp_server_names(),
            home_label,
            codex_path: view.get_os("PATH").map(ToOwned::to_owned),
        })
    }

    /// The models a chat drives through the Codex pipe (CP §4.4): every
    /// catalog model Codex lists for the login, with the pure catalog
    /// written under Quip's state for the threads. No credential is
    /// resolved or held: Codex supplies its own login.
    #[allow(clippy::too_many_arguments)]
    fn pipe_endpoint(
        &self,
        config: &CodexConfig,
        view: &EnvView,
        settings: &CodexProviderSettings,
        home: &Path,
        provider_id: &str,
        kind: PipeKind,
        facts: &mut PipeFacts,
        wait: Option<Duration>,
    ) -> CodexState {
        let (Some(pipe), Some(state)) = (self.pipes.pipe(home, &settings.pipe), self.pipes.state())
        else {
            return CodexState::Unavailable {
                code: "codex.pipe_unavailable",
                text: "This Quip daemon has no state directory for the Codex pipe.".into(),
            };
        };
        facts.pipe = Some(Arc::clone(&pipe));
        // A version the pipe's gate refuses, such as one whose calibration
        // failed or couldn't finish, is shown before a turn fails on it.
        if let Some((code, text)) = pipe.standing_refusal() {
            let code = [
                quip_models::wire::codex_pipe::CALIBRATION_FAILED,
                quip_models::wire::codex_pipe::CALIBRATION_UNFINISHED,
                quip_models::wire::codex_pipe::VERSION_BLOCKED,
            ]
            .into_iter()
            .find(|known| *known == code)
            .unwrap_or(quip_models::wire::codex_pipe::VERSION_BLOCKED);
            let text = if text.ends_with('.') {
                text
            } else {
                format!("{text}.")
            };
            return CodexState::Unavailable { code, text };
        }
        let spawner = CachingSpawner::bounded(
            Arc::new(ProcessSpawner::new(std::env::temp_dir())),
            &self.codex_statics,
            wait,
        );
        let (catalog, _) = load_catalog(config, view, &spawner);
        if spawner.pending() {
            return checking_codex(settings);
        }
        let listed = listing(
            config,
            &catalog.entries,
            ListingPath::Pipe {
                openai: config.is_openai_provider(provider_id),
                chatgpt: kind == PipeKind::Chatgpt,
            },
            settings,
        );
        let labels = RowLabels::pipe(kind, provider_id);
        let models: Vec<CodexModel> = listed
            .models
            .iter()
            .map(|model| codex_model(config, model, settings, &labels))
            .collect();
        if models.is_empty() {
            return CodexState::Unavailable {
                code: "codex.pipe_catalog",
                text: NO_PIPE_MODELS.into(),
            };
        }
        let slugs: Vec<&str> = models
            .iter()
            .map(|model| model.external().wire_model.as_str())
            .collect();
        let written = PureCatalog::build(catalog.bytes.as_slice(), &slugs)
            .map_err(|error| error.message)
            .and_then(|pure| {
                pure.write(&state.join("catalog"))
                    .map_err(|error| error.kind().to_string())
            });
        let catalog = match written {
            Ok(catalog) => catalog,
            Err(reason) => {
                return CodexState::Unavailable {
                    code: "codex.pipe_catalog",
                    text: format!(
                        "Quip couldn't prepare the catalog for its Codex pipe threads ({reason}); \
                         Codex's models_cache.json or `codex debug models --bundled` must list \
                         the models."
                    ),
                };
            }
        };
        CodexState::Ready(Box::new(ReadyCodex {
            transport: CodexTransport::Pipe(PipeRoute {
                pipe,
                kind,
                provider_id: provider_id.to_owned(),
                gateway: None,
                catalog,
                disabled_mcp_servers: config.view.mcp_server_names(),
                home_label: facts.home_label.clone(),
                codex_path: view.get_os("PATH").map(ToOwned::to_owned),
            }),
            commands: Vec::new(),
            default_model: listed.default.map(|slug| format!("{CODEX_PREFIX}{slug}")),
            models,
            credentials: Vec::new(),
            host: PIPE_LABEL.into(),
        }))
    }

    /// Resolve only the static catalog for an explicit agent model search.
    /// Looking for an alias must never start a Codex login query.
    pub(in crate::execution) fn prepare_codex_catalog(
        &self,
        environment: &ChatEnvironment,
        settings: &ProvidersSettings,
        generation: u64,
    ) {
        if self.codex(environment, settings, generation).pending {
            self.codex_within(environment, settings, generation, None);
        }
    }

    /// Reads the Codex login through the pipe when the chat's resolution
    /// waits on it (CP §3.1), then resolves again at the next look. Called
    /// only before a request for one of the chat's Codex models, never to
    /// list them, so Quip connects to the daemon only for a chat that uses
    /// a Codex model, whose route carries the one-time notice.
    pub(crate) async fn prepare_codex(
        &self,
        environment: &ChatEnvironment,
        settings: &ProvidersSettings,
        generation: u64,
    ) {
        let mut resolution = self.codex(environment, settings, generation);
        if resolution.pending {
            // A listing went on without a static `codex` query's answer:
            // the request waits for it.
            resolution = self.codex_within(environment, settings, generation, None);
        }
        let Some((pipe, home_label)) = resolution.pending_login() else {
            return;
        };
        self.pipes.read_login(&pipe, &home_label).await;
        lock(&self.codex_cache).remove(&environment.key);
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
        // The request's own read of the login didn't settle it: the models
        // were listed only on the chance of a ChatGPT login.
        if resolution.pipe.login_pending {
            return Routing::Blocked(format!(
                "provider_unavailable: {}. Quip hasn't read Codex's login through the Codex \
                 daemon for {} yet; try again.",
                quip_external_config::guidance::CODEX_NEEDS_CODEX_LOGIN.code,
                resolution.pipe.home_label
            ));
        }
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
        let wire = model.external().wire_model.clone();
        let mut notices = Vec::new();
        let (provider, permit) = match model.transport(ready) {
            CodexTransport::Direct(provider) => {
                let responses = ResponsesSettings {
                    effort,
                    summary,
                    verbosity: model.knobs.verbosity.clone(),
                    images: model.row.images,
                    prompt_cache_key: Some(session.to_string()),
                    id: Some(model.row.id.clone()),
                    seals: Some(Arc::clone(state.seals())),
                    ..ResponsesSettings::new(wire)
                };
                (
                    ModelProvider::from(provider.with_settings(responses)),
                    self.codex_permit(resolution.settings.max_concurrent_requests),
                )
            }
            CodexTransport::Pipe(route) => {
                let pipe_settings = &resolution.settings.pipe;
                let settings = PipeRouteSettings {
                    gateway: route.gateway.clone(),
                    effort,
                    summary,
                    verbosity: model.knobs.verbosity.clone(),
                    service_tier: match pipe_settings.service_tier {
                        ServiceTierSetting::Default => ServiceTier::Clear,
                        ServiceTierSetting::Inherit => ServiceTier::Inherit,
                        ServiceTierSetting::Fast => ServiceTier::Named("fast".into()),
                        ServiceTierSetting::Flex => ServiceTier::Named("flex".into()),
                    },
                    images: model.row.images,
                    disabled_mcp_servers: route.disabled_mcp_servers.clone(),
                    id: Some(model.row.id.clone()),
                    seals: Some(Arc::clone(state.seals())),
                    session: pipe_settings.session_threads.then(|| session.to_string()),
                    report_notices: true,
                    codex_path: route.codex_path.clone(),
                    ..PipeRouteSettings::new(wire, &route.provider_id, route.catalog.clone())
                };
                // Every route carries the notice until a client has it.
                let home = route.pipe.codex_home();
                if self.pipes.notice_due(home, route.kind) {
                    let notice =
                        first_use_notice(route.kind, &route.home_label, env!("CARGO_PKG_VERSION"));
                    self.pipes.offer(&notice, home, route.kind);
                    notices.push(notice);
                }
                (
                    ModelProvider::from(CodexPipeProvider::new(Arc::clone(&route.pipe), settings)),
                    self.pipes.permit(pipe_settings, route.kind),
                )
            }
        };
        Routing::Ready(Box::new(InferenceRoute {
            provider,
            estimator: Some(Arc::new(ExternalEstimator::new(
                model.row.id.clone(),
                TokenCounter::OpenAiEstimate,
                state,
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
    }

    /// Releases the threads an ended Quip left in the Codex daemon of this
    /// daemon's own `CODEX_HOME` (CP §14.2), in the background, when the
    /// pipe may be used and its leases name any. `env` is the Quip daemon's
    /// environment, which names that home. Chats with another `CODEX_HOME`
    /// are swept when their pipe first connects. Returns the sweep it
    /// started, if any.
    pub(crate) fn sweep_at_start(
        &self,
        settings: &ProvidersSettings,
        env: &EnvView,
    ) -> Option<tokio::task::JoinHandle<std::result::Result<SweepReport, PipeError>>> {
        let codex = &settings.codex;
        if codex.enabled == ProviderEnabled::Off
            || !codex.pipe.enabled
            || codex.transport == crate::settings::CodexTransportSetting::Direct
            || codex.profile.is_some()
        {
            return None;
        }
        let home = codex_config::home(env, &RealFs).ok()?;
        let pipe = self.pipes.pipe(&home.path, &codex.pipe)?;
        if !pipe.has_leftovers() {
            return None;
        }
        let runtime = tokio::runtime::Handle::try_current().ok()?;
        Some(runtime.spawn(async move { pipe.sweep().await }))
    }

    /// Records as shown the one-time notices among `notices`, which a
    /// client was just handed in a turn preview (CP §3.4, CT §3.3).
    pub(crate) fn notices_delivered(&self, notices: &[String]) {
        self.notices.delivered(notices);
    }

    /// Codex's concurrency permit, separate from Claude's and from local
    /// admission.
    fn codex_permit(&self, size: u32) -> Arc<Semaphore> {
        permit(&self.codex_permits, (PermitClass::Configured, size))
    }
}

#[cfg(test)]
impl ExternalProviders {
    /// Makes the user's Codex daemon look as `presence` has it, and its
    /// login as `login` has it, without one; `None` leaves each to the
    /// files and the pipe.
    pub(crate) fn fake_codex_daemon(
        &self,
        presence: Option<quip_models::wire::codex_pipe::DaemonPresence>,
        login: Option<Login>,
    ) {
        let mut fake = lock(&self.pipes.fake);
        fake.presence = presence;
        fake.login = login;
    }
}

/// The transport kind a status names while the login is still to read.
const PENDING_KIND: &str = "codex_login";

/// The login a status names while it is still to read.
const PENDING_LOGIN: &str = "Codex's own login, read at the first request";

/// The state a verdict that isn't ready gives, with the transport's hint
/// after its guidance.
fn verdict_state(
    settings: &CodexProviderSettings,
    verdict: &resolver::Verdict,
    hint: Option<PipeHint>,
) -> CodexState {
    let Some(reason) = verdict.reason() else {
        return CodexState::Unavailable {
            code: "codex.pipe_unavailable",
            text: "Quip found no route for this Codex provider.".into(),
        };
    };
    let text = match hint {
        Some(hint) => format!("{} {}", reason.text, hint.guidance().text),
        None => reason.text.clone(),
    };
    match verdict {
        resolver::Verdict::NotConfigured(_) => not_configured_codex(settings, reason.code, &text),
        _ => CodexState::Unavailable {
            code: reason.code,
            text,
        },
    }
}

/// The reason code of a resolution made while a static `codex` query was
/// still running.
pub(crate) const CODEX_CHECKING_CLI: &str = quip_types::CHECKING_CODES[2];

/// The short state a chat shows while `codex --version` or its bundled
/// catalog is still being read: hidden under `auto`, which may find nothing
/// to list, and unavailable under `on`. The next look has the answer.
fn checking_codex(settings: &CodexProviderSettings) -> CodexState {
    let text = "Quip is still asking `codex` for its version and models; they are listed once \
                it answers."
        .to_owned();
    if settings.enabled == ProviderEnabled::Auto {
        CodexState::Disabled {
            code: CODEX_CHECKING_CLI,
            text,
        }
    } else {
        CodexState::Unavailable {
            code: CODEX_CHECKING_CLI,
            text,
        }
    }
}

impl CodexState {
    /// Whether it was made while a static `codex` query was still running.
    fn is_checking(&self) -> bool {
        match self {
            Self::Disabled { code, .. } | Self::Unavailable { code, .. } => {
                *code == CODEX_CHECKING_CLI
            }
            Self::Ready(_) => false,
        }
    }
}

pub(crate) const NO_PIPE_MODELS: &str = "No selected model is in the Codex pipe catalog. Check the Codex catalog and configured model names.";

fn no_models() -> CodexState {
    CodexState::Unavailable {
        code: "codex.no_models",
        text: "Quip found no Codex model it can drive: set model in Codex's config.toml, or list \
               one in [providers.codex] models."
            .into(),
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
    use quip_models::wire::codex_pipe::{AccountKind, AccountSummary, DaemonPresence};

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
        configured_on(root, config, catalog, "/nonexistent")
    }

    /// [`configured`] with `path` as the chat's `PATH`.
    fn configured_on(
        root: &Path,
        config: &str,
        catalog: &[CatalogEntry],
        path: &str,
    ) -> ChatEnvironment {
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
                ("PATH", path),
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

    /// Providers with Quip state under `state`, whose daemon looks
    /// `presence` and whose login reads `login`, without a daemon.
    fn piped(
        state: &Path,
        presence: Option<DaemonPresence>,
        login: Option<Login>,
    ) -> ExternalProviders {
        let providers = ExternalProviders::with_state(state);
        providers.fake_codex_daemon(presence, login);
        providers
    }

    fn chatgpt(plan: &str) -> Login {
        Login::Read(Some(AccountSummary {
            kind: AccountKind::Chatgpt,
            plan_type: Some(plan.into()),
        }))
    }

    fn api_key() -> Login {
        Login::Read(Some(AccountSummary {
            kind: AccountKind::ApiKey,
            plan_type: None,
        }))
    }

    /// The catalog of a ChatGPT login: one model the API serves, one it
    /// doesn't, and one on the Responses Lite shape.
    fn chatgpt_catalog() -> Vec<CatalogEntry> {
        let mut only = gpt("gpt-chat-only", 272_000);
        only.supported_in_api = Some(false);
        let mut lite = gpt("gpt-lite", 272_000);
        lite.use_responses_lite = Some(true);
        lite.tool_mode = Some(catalog::CODE_MODE_ONLY.into());
        vec![gpt("gpt-5.5", 272_000), only, lite]
    }

    fn static_gateway() -> String {
        GATEWAY
            .replace(
                r#"env_key = "GATEWAY_KEY""#,
                &format!("experimental_bearer_token = {BEARER:?}"),
            )
            .replace("gpt-5.5", "gpt-6.3-astra")
    }

    fn gateway_catalog() -> Vec<CatalogEntry> {
        let mut astra = gpt("gpt-6.3-astra", 272_000);
        astra.priority = Some(0);
        astra.use_responses_lite = Some(true);
        astra.tool_mode = Some(catalog::CODE_MODE_ONLY.into());
        astra
            .supported_reasoning_levels
            .extend(
                ["max", "ultra", "persistent"].map(|effort| catalog::ReasoningLevel {
                    effort: effort.into(),
                    description: String::new(),
                }),
            );
        let mut sol = astra.clone();
        sol.slug = "gpt-6.2-sol".into();
        sol.context_window = Some(500_000);
        sol.priority = Some(1);
        sol.supported_reasoning_levels.pop();
        let mut hidden = gpt("gpt-hidden", 272_000);
        hidden.visibility = Some("hide".into());
        let mut plan_only = gpt("gpt-plan", 272_000);
        plan_only.supported_in_api = Some(false);
        let mut direct = gpt("gpt-5.5", 272_000);
        direct.priority = Some(2);
        vec![direct, sol, hidden, plan_only, astra, gpt("other", 272_000)]
    }

    #[test]
    fn a_gpt_gateway_routes_only_the_models_that_need_the_pipe() {
        let root = tempfile::tempdir().unwrap();
        let environment = configured(root.path(), &static_gateway(), &gateway_catalog());
        let providers = piped(
            &root.path().join("state"),
            Some(DaemonPresence::Running),
            None,
        );
        let mut settings = enabled(ProviderEnabled::Auto);
        settings.codex.models = vec!["other-extra".into(), "gpt-6.2-sol".into()];
        let resolution = providers.codex(&environment, &settings, 0);
        assert_eq!(
            ids(&resolution),
            [
                "codex/gpt-6.3-astra",
                "codex/gpt-6.2-sol",
                "codex/gpt-5.5",
                "codex/other-extra"
            ]
        );
        let CodexState::Ready(ready) = &resolution.state else {
            panic!("ready")
        };
        assert_eq!(ready.default_model.as_deref(), Some("codex/gpt-6.3-astra"));
        assert!(resolution.pending_login().is_none());
        for (id, window, persistent) in [
            ("codex/gpt-6.3-astra", 272_000, true),
            ("codex/gpt-6.2-sol", 500_000, false),
        ] {
            let model = resolution.model(id).unwrap();
            let info = model.external();
            assert!(!info.untested);
            assert_eq!(info.api_window, window);
            assert!(info.offers_effort("ultra"));
            assert_eq!(info.offers_effort("persistent"), persistent);
            assert_eq!(info.endpoint_label, "Codex pipe (127.0.0.1:9)");
            let Some(CodexTransport::Pipe(pipe)) = model.companion.as_deref() else {
                panic!("missing pipe")
            };
            assert_eq!(pipe.provider_id, "gateway");
            assert!(pipe.catalog.lite(&info.wire_model));
            assert!(!pipe.catalog.lists("gpt-5.5"));
            assert_eq!(
                resolution.review_image_profile(model),
                Some(ImageTokenProfile::OpenAiOriginal)
            );
            let step = route(&providers, &environment, &resolution, id);
            assert!(matches!(step.provider, ModelProvider::CodexPipe(_)));
            assert_eq!(step.notices.len(), 1);
        }
        for id in ["codex/gpt-5.5", "codex/other-extra"] {
            assert_eq!(
                resolution.review_image_profile(resolution.model(id).unwrap()),
                Some(ImageTokenProfile::OpenAiResponses)
            );
            let step = route(&providers, &environment, &resolution, id);
            assert!(matches!(step.provider, ModelProvider::Responses(_)));
            assert!(step.notices.is_empty());
        }
        assert!(
            !serde_json::to_string(&resolution.status())
                .unwrap()
                .contains(BEARER)
        );
    }

    #[test]
    fn gateway_destination_changes_invalidate_child_routes_and_seals() {
        let root = tempfile::tempdir().unwrap();
        let providers = piped(
            &root.path().join("state"),
            Some(DaemonPresence::Running),
            None,
        );
        let resolve = |address: &str| {
            let env = configured(
                root.path(),
                &static_gateway().replace("127.0.0.1:9/v1", address),
                &gateway_catalog(),
            );
            let resolution = providers.codex(&env, &enabled(ProviderEnabled::Auto), 0);
            let id = "codex/gpt-6.3-astra";
            let row = &resolution.model(id).unwrap().row;
            let ModelProvider::CodexPipe(provider) =
                route(&providers, &env, &resolution, id).provider
            else {
                panic!("expected a pipe")
            };
            (
                quip_types::AgentModelRoute::from(row),
                provider.endpoint_key().clone(),
            )
        };
        let (saved, key) = resolve("127.0.0.1:9/v1");
        for other in ["127.0.0.1:8/v1", "127.0.0.2:9/v1"] {
            let (current, other_key) = resolve(other);
            assert_ne!(current, saved);
            assert_ne!(other_key, key);
        }
        let (same_host, moved) = resolve("127.0.0.1:9/private");
        assert_eq!(saved, same_host);
        assert_ne!(key, moved);
    }

    #[test]
    fn gateway_pipe_limits_and_failures_keep_the_direct_default() {
        use crate::settings::CodexTransportSetting;
        let root = tempfile::tempdir().unwrap();
        let environment = configured(root.path(), &static_gateway(), &gateway_catalog());
        let state = root.path().join("state");
        let check = |providers: ExternalProviders, settings: ProvidersSettings, expected: &str| {
            let resolution = providers.codex(&environment, &settings, 0);
            assert_eq!(ids(&resolution), ["codex/gpt-5.5"]);
            let reason = resolution.unavailable("codex/gpt-6.3-astra").unwrap();
            assert!(reason.contains(expected), "{reason}");
            let CodexState::Ready(ready) = &resolution.state else {
                panic!("ready")
            };
            assert_eq!(ready.default_model.as_deref(), Some("codex/gpt-5.5"));
            assert!(matches!(
                route(&providers, &environment, &resolution, "codex/gpt-5.5").provider,
                ModelProvider::Responses(_)
            ));
        };
        let settings = enabled(ProviderEnabled::Auto);
        check(
            piped(&state, Some(DaemonPresence::NotRunning), None),
            settings.clone(),
            "codex.pipe_daemon_not_running",
        );
        check(
            piped(
                &state,
                Some(DaemonPresence::Untrusted("bad socket".into())),
                None,
            ),
            settings.clone(),
            "codex.pipe_socket_untrusted",
        );
        let running = || piped(&state, Some(DaemonPresence::Running), None);
        let mut direct = settings.clone();
        direct.codex.transport = CodexTransportSetting::Direct;
        check(running(), direct, "codex.model_not_listed");
        let mut off = settings.clone();
        off.codex.pipe.enabled = false;
        check(running(), off, "codex.model_not_listed");
        let mut overridden = settings.clone();
        overridden.codex.credential_env = Some("GATEWAY_KEY".into());
        check(running(), overridden, "codex.model_not_listed");
        let by_env = configured(&root.path().join("env"), GATEWAY, &gateway_catalog());
        let env_resolution = running().codex(&by_env, &settings, 0);
        assert_eq!(ids(&env_resolution), ["codex/gpt-5.5"]);
        let blocked = root.path().join("unwritable");
        std::fs::write(&blocked, "occupied").unwrap();
        check(
            piped(&blocked, Some(DaemonPresence::Running), None),
            settings,
            "codex.pipe_catalog",
        );
    }

    #[test]
    fn unrelated_gateway_keeps_its_configured_model_and_extras() {
        let root = tempfile::tempdir().unwrap();
        let environment = configured(
            root.path(),
            &static_gateway().replace("gpt-6.3-astra", "qwen3:32b"),
            &gateway_catalog(),
        );
        let providers = piped(
            &root.path().join("state"),
            Some(DaemonPresence::Running),
            None,
        );
        let mut settings = enabled(ProviderEnabled::Auto);
        settings.codex.models = vec!["extra".into()];
        let resolution = providers.codex(&environment, &settings, 0);
        assert_eq!(ids(&resolution), ["codex/qwen3:32b", "codex/extra"]);
        assert!(!root.path().join("state/codex-pipe/catalog").exists());
    }

    fn ids(resolution: &CodexResolution) -> Vec<&str> {
        resolution
            .models()
            .iter()
            .map(|model| model.row.id.as_str())
            .collect()
    }

    fn route(
        providers: &ExternalProviders,
        environment: &ChatEnvironment,
        resolution: &CodexResolution,
        id: &str,
    ) -> Box<InferenceRoute> {
        let model = resolution.model(id).expect("listed");
        match providers.route_codex(
            environment,
            SessionId::new(),
            resolution,
            model,
            &ChatModelPreferences::default(),
            ContextOverrides::default(),
        ) {
            Routing::Ready(route) => route,
            Routing::Blocked(reason) => panic!("blocked: {reason}"),
        }
    }

    #[test]
    fn a_chatgpt_login_lists_every_catalog_model_through_the_pipe_with_its_notice_once() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state");
        let environment = configured(root.path(), "model = \"gpt-5.5\"\n", &chatgpt_catalog());
        let providers = piped(&state, Some(DaemonPresence::Running), Some(chatgpt("plus")));
        let resolution = providers.codex(&environment, &enabled(ProviderEnabled::Auto), 0);
        let status = resolution.status();
        assert_eq!(status.state, ProviderState::Ready, "{status:?}");
        assert_eq!(status.endpoint, "Codex pipe");
        assert!(status.credentials.is_empty());
        let transport = status.transport.clone().unwrap();
        assert_eq!(transport.transport, "codex-pipe");
        assert_eq!(transport.kind, "chatgpt");
        assert_eq!(transport.login, "ChatGPT login (plus)");
        assert_eq!(status.auth(), Some(quip_types::ProviderAuth::Subscription));
        // The API's filters don't apply: Codex drives every catalog model.
        assert_eq!(
            ids(&resolution),
            ["codex/gpt-5.5", "codex/gpt-chat-only", "codex/gpt-lite"]
        );
        let row = &resolution.model("codex/gpt-lite").unwrap().row;
        let external = row.external.as_ref().unwrap();
        assert_eq!(external.endpoint_label, "Codex pipe");
        assert!(!external.untested && external.via.is_none());
        assert_eq!(external.billing, Billing::Unknown);
        // The pure catalog holds exactly the listed models.
        let catalogs: Vec<_> = std::fs::read_dir(state.join("codex-pipe/catalog"))
            .unwrap()
            .flatten()
            .collect();
        assert_eq!(catalogs.len(), 1);
        let pure: serde_json::Value =
            serde_json::from_slice(&std::fs::read(catalogs[0].path()).unwrap()).unwrap();
        assert_eq!(pure["models"].as_array().unwrap().len(), 3);

        // Every route carries the notice until a client has it: a route
        // whose preview nobody fetched, such as a summary's or an unwatched
        // agent's, leaves it for the next one.
        let first = route(&providers, &environment, &resolution, "codex/gpt-5.5");
        assert_eq!(first.notices.len(), 1);
        assert!(
            first.notices[0].contains("ChatGPT plan"),
            "{:?}",
            first.notices
        );
        assert!(matches!(first.provider, ModelProvider::CodexPipe(_)));
        assert_eq!(first.permit.available_permits(), 2);
        let again = route(&providers, &environment, &resolution, "codex/gpt-chat-only");
        assert_eq!(again.notices, first.notices);
        assert!(Arc::ptr_eq(&first.permit, &again.permit));
        assert!(!state.join(super::super::notices::NOTICES_FILE).exists());
        // Another notice text a client was handed records nothing.
        providers.notices_delivered(&["Quip is using the Codex pipe.".into()]);
        assert_eq!(
            route(&providers, &environment, &resolution, "codex/gpt-5.5").notices,
            first.notices
        );
        // Once a client has it, no route carries it again, nor does
        // another daemon over the same state.
        providers.notices_delivered(&first.notices);
        assert!(
            route(&providers, &environment, &resolution, "codex/gpt-5.5")
                .notices
                .is_empty()
        );
        let other = piped(&state, Some(DaemonPresence::Running), Some(chatgpt("plus")));
        let resolution = other.codex(&environment, &enabled(ProviderEnabled::Auto), 0);
        assert!(
            route(&other, &environment, &resolution, "codex/gpt-5.5")
                .notices
                .is_empty()
        );
    }

    /// The sweep at the Quip daemon's start (CP §14.2) looks at the home
    /// its own environment names, runs only when the pipe may be used and
    /// leases there name leftovers, and keeps a lease whose release
    /// failed. No daemon answers under the temporary home, so the sweep
    /// fails before any connect.
    #[tokio::test]
    async fn the_start_sweep_releases_only_leftovers_of_the_daemons_own_home() {
        use crate::settings::CodexTransportSetting as Transport;
        use sha2::Digest;
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("codex");
        std::fs::create_dir_all(&home).unwrap();
        let state = root.path().join("state");
        let providers = ExternalProviders::with_state(&state);
        let env = EnvView::from_vars([("CODEX_HOME", home.to_str().unwrap())]);
        let settings = |change: &dyn Fn(&mut ProvidersSettings)| {
            let mut settings = enabled(ProviderEnabled::Auto);
            change(&mut settings);
            settings
        };
        let auto = settings(&|_| {});
        // No leases: nothing to sweep.
        assert!(providers.sweep_at_start(&auto, &env).is_none());

        // A lease whose owner is gone, as a crashed Quip leaves it.
        let leases = state.join("codex-pipe/leases");
        std::fs::create_dir_all(&leases).unwrap();
        let canonical = std::fs::canonicalize(&home).unwrap();
        let digest = sha2::Sha256::digest(canonical.as_os_str().as_encoded_bytes());
        let key: String = digest[..8]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let lease = leases.join("thread-1.json");
        std::fs::write(
            &lease,
            serde_json::json!({
                "version": 1, "codex_home_key": key, "socket": "/nonexistent.sock",
                "thread_id": "thread-1", "turn_id": null, "owner": "gone", "quip_pid": 1,
                "quip_started_at": "2026-12-11T00:00:00Z", "connection_epoch": 1,
                "created_at": "2026-12-11T00:00:00Z",
            })
            .to_string(),
        )
        .unwrap();

        // Not while the pipe can't be used, nor for another home.
        for off in [
            settings(&|settings| settings.codex.enabled = ProviderEnabled::Off),
            settings(&|settings| settings.codex.pipe.enabled = false),
            settings(&|settings| settings.codex.transport = Transport::Direct),
            settings(&|settings| settings.codex.profile = Some("work".into())),
        ] {
            assert!(providers.sweep_at_start(&off, &env).is_none());
        }
        let elsewhere = root.path().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        let other = EnvView::from_vars([("CODEX_HOME", elsewhere.to_str().unwrap())]);
        assert!(providers.sweep_at_start(&auto, &other).is_none());

        // The daemon's own home: the sweep runs, finds no daemon, and keeps
        // the lease for the next one.
        let sweep = providers.sweep_at_start(&auto, &env).expect("a sweep");
        assert!(matches!(
            sweep.await.unwrap(),
            Err(PipeError::DaemonNotRunning)
        ));
        assert!(lease.exists());
    }

    /// Quip's `[providers.codex] profile` names a Codex profile layer the
    /// daemon's threads can't take, so the pipe isn't used for it: EP's
    /// guidance with the profile's sentence, or `codex.pipe_profile` when
    /// forced, and nothing reads the login.
    #[test]
    fn a_quip_profile_keeps_the_codex_login_off_the_pipe() {
        use crate::settings::CodexTransportSetting as Transport;
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state");
        let environment = configured(root.path(), "model = \"gpt-5.5\"\n", &chatgpt_catalog());
        std::fs::write(
            root.path().join("codex/work.config.toml"),
            "model_provider = \"corp\"\n[model_providers.corp]\nname = \"Corp\"\n\
             base_url = \"https://corp.example.com/v1\"\nrequires_openai_auth = true\n",
        )
        .unwrap();
        // A login the pipe would read as ChatGPT if it were asked.
        let providers = piped(&state, Some(DaemonPresence::Running), Some(chatgpt("plus")));
        let mut settings = enabled(ProviderEnabled::On);
        settings.codex.profile = Some("work".into());
        let status = providers.codex(&environment, &settings, 0).status();
        assert_eq!(status.state, ProviderState::Unavailable, "{status:?}");
        assert_eq!(status.code, "codex.needs_codex_login");
        assert!(
            status
                .guidance
                .ends_with("remove profile to let Quip use your Codex login through the pipe."),
            "{}",
            status.guidance
        );
        assert!(status.transport.is_none());
        settings.codex.transport = Transport::CodexPipe;
        let status = providers.codex(&environment, &settings, 1).status();
        assert_eq!(
            (status.state, status.code.as_str()),
            (ProviderState::Unavailable, "codex.pipe_profile")
        );
        // Without the profile the same login takes the pipe.
        settings.codex.transport = Transport::Auto;
        settings.codex.profile = None;
        let status = providers.codex(&environment, &settings, 2).status();
        assert_eq!(status.state, ProviderState::Ready, "{status:?}");
        assert_eq!(status.transport.unwrap().kind, "chatgpt");
    }

    /// Chats whose `PATH`s differ share their home's pipe, so its session
    /// threads and its thread cap, however often they resolve again; each
    /// route carries its own chat's `PATH` for calibration.
    #[test]
    fn chats_with_different_paths_share_one_pipe_and_calibrate_on_their_own_path() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state");
        let config = "model = \"gpt-5.5\"\n";
        let one = configured_on(root.path(), config, &chatgpt_catalog(), "/nonexistent");
        let two = configured_on(root.path(), config, &chatgpt_catalog(), "/other/bin");
        let providers = piped(&state, Some(DaemonPresence::Running), Some(chatgpt("plus")));
        let settings = enabled(ProviderEnabled::Auto);
        let pipe_of = |environment: &ChatEnvironment, generation| {
            let resolution = providers.codex(environment, &settings, generation);
            let route = route(&providers, environment, &resolution, "codex/gpt-5.5");
            let ModelProvider::CodexPipe(provider) = &route.provider else {
                panic!("not the pipe");
            };
            (
                Arc::clone(provider.pipe()),
                provider.settings().codex_path.clone(),
            )
        };
        let (first, path) = pipe_of(&one, 0);
        assert_eq!(path.as_deref(), Some("/nonexistent".as_ref()));
        let (other, path) = pipe_of(&two, 0);
        assert_eq!(path.as_deref(), Some("/other/bin".as_ref()));
        assert!(Arc::ptr_eq(&first, &other));
        // A new resolution of the first chat, as after the cache's TTL,
        // still finds the same pipe.
        let (again, _) = pipe_of(&one, 1);
        assert!(Arc::ptr_eq(&first, &again));
        assert_eq!(first.options().codex_path, None);
    }

    #[test]
    fn an_api_key_login_bills_per_token_lists_the_api_models_and_takes_four_permits() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state");
        let environment = configured(root.path(), "model = \"gpt-5.5\"\n", &chatgpt_catalog());
        let providers = piped(&state, Some(DaemonPresence::Running), Some(api_key()));
        let mut settings = enabled(ProviderEnabled::Auto);
        let resolution = providers.codex(&environment, &settings, 0);
        assert_eq!(ids(&resolution), ["codex/gpt-5.5", "codex/gpt-lite"]);
        let status = resolution.status();
        assert_eq!(status.transport.as_ref().unwrap().kind, "api_key_login");
        assert_eq!(status.auth(), Some(quip_types::ProviderAuth::ApiKey));
        let row = &resolution.model("codex/gpt-5.5").unwrap().row;
        assert_eq!(row.external.as_ref().unwrap().billing, Billing::Metered);
        let route_ = route(&providers, &environment, &resolution, "codex/gpt-5.5");
        assert_eq!(route_.permit.available_permits(), 4);
        assert!(route_.notices[0].contains("billed to the owner"));
        providers.notices_delivered(&route_.notices);
        // max_concurrent sets the permits whatever the login.
        settings.codex.pipe.max_concurrent = 3;
        let resolution = providers.codex(&environment, &settings, 1);
        let route_ = route(&providers, &environment, &resolution, "codex/gpt-5.5");
        assert_eq!(route_.permit.available_permits(), 3);
        assert!(route_.notices.is_empty());
    }

    /// The selection matrix at the daemon (CP §3.1): verdict x transport x
    /// `pipe.enabled` x daemon presence, under `auto` and `on`.
    #[test]
    fn the_transport_follows_the_verdict_the_settings_and_the_daemon() {
        use crate::settings::CodexTransportSetting as Transport;
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state");
        let bare = configured(root.path(), "model = \"gpt-5.5\"\n", &chatgpt_catalog());
        let gateway = configured(&root.path().join("gw"), GATEWAY, &[gpt("gpt-5.5", 272_000)]);
        const UNTRUSTED: &str = "the daemon directory's mode is not 0700";
        let mut generation = 0;
        for presence in [
            DaemonPresence::Running,
            DaemonPresence::NotRunning,
            DaemonPresence::Untrusted(UNTRUSTED.into()),
        ] {
            for transport in [Transport::Auto, Transport::Direct, Transport::CodexPipe] {
                for pipe_enabled in [true, false] {
                    for on in [false, true] {
                        generation += 1;
                        let providers = piped(&state, Some(presence.clone()), Some(chatgpt("pro")));
                        let mut settings = enabled(if on {
                            ProviderEnabled::On
                        } else {
                            ProviderEnabled::Auto
                        });
                        settings.codex.transport = transport;
                        settings.codex.pipe.enabled = pipe_enabled;
                        let case = format!("{presence:?} {transport:?} {pipe_enabled} on={on}");
                        let forced = transport == Transport::CodexPipe;
                        // Hidden under auto, unusable under on.
                        let unconfigured = if on {
                            ProviderState::Unavailable
                        } else {
                            ProviderState::Disabled
                        };
                        let blocked = |presence: &DaemonPresence| match presence {
                            DaemonPresence::Running => (ProviderState::Ready, ""),
                            DaemonPresence::NotRunning => {
                                (unconfigured, "codex.pipe_daemon_not_running")
                            }
                            DaemonPresence::Untrusted(_) => {
                                (ProviderState::Unavailable, "codex.pipe_socket_untrusted")
                            }
                        };

                        // Codex's own login, which the pipe reads as ChatGPT.
                        let expected = if transport == Transport::Direct {
                            (unconfigured, "codex.needs_codex_login")
                        } else if !pipe_enabled {
                            if forced {
                                (ProviderState::Unavailable, "codex.pipe_off")
                            } else {
                                (unconfigured, "codex.needs_codex_login")
                            }
                        } else if presence == DaemonPresence::NotRunning && !forced {
                            (unconfigured, "codex.needs_codex_login")
                        } else {
                            blocked(&presence)
                        };
                        let status = providers.codex(&bare, &settings, generation).status();
                        assert_eq!((status.state, status.code.as_str()), expected, "{case}");
                        match expected.0 {
                            ProviderState::Ready => {
                                assert_eq!(status.transport.unwrap().kind, "chatgpt", "{case}");
                            }
                            _ => assert!(status.transport.is_none(), "{case}"),
                        }
                        if expected.1 == "codex.pipe_socket_untrusted" {
                            assert!(status.guidance.contains(UNTRUSTED), "{case}");
                        }
                        let hinted = transport == Transport::Auto && !pipe_enabled;
                        assert_eq!(
                            status
                                .guidance
                                .contains("set `[providers.codex.pipe] enabled = true`"),
                            hinted,
                            "{case}: {}",
                            status.guidance
                        );

                        // A gateway with a bearer goes direct unless forced.
                        let expected = if !forced {
                            (ProviderState::Ready, "")
                        } else if !pipe_enabled {
                            (ProviderState::Unavailable, "codex.pipe_off")
                        } else {
                            blocked(&presence)
                        };
                        let status = providers.codex(&gateway, &settings, generation).status();
                        assert_eq!((status.state, status.code.as_str()), expected, "{case}");
                        if expected.0 == ProviderState::Ready {
                            let piped = status.transport.map(|transport| transport.kind);
                            if forced {
                                assert_eq!(status.endpoint, "Codex pipe", "{case}");
                                assert_eq!(piped.as_deref(), Some("forced"), "{case}");
                            } else {
                                assert_eq!(status.endpoint, "127.0.0.1", "{case}");
                                assert_eq!(piped, None, "{case}");
                            }
                        }
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn a_login_still_to_read_lists_without_connecting_and_a_failed_read_names_the_daemon() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state");
        let environment = configured(root.path(), "model = \"gpt-5.5\"\n", &chatgpt_catalog());
        // The socket looks there, but nothing answers under the temporary
        // home: the read fails before any connect.
        let providers = piped(&state, Some(DaemonPresence::Running), None);
        let settings = enabled(ProviderEnabled::On);
        // Listed as a ChatGPT login lists them, without reading the login,
        // so without the notice; nothing routes until it is read.
        let waiting = providers.codex(&environment, &settings, 0);
        let status = waiting.status();
        assert_eq!(status.state, ProviderState::Ready, "{status:?}");
        assert_eq!(status.auth(), None);
        let transport = status.transport.unwrap();
        assert_eq!(transport.kind, "codex_login");
        assert_eq!(
            transport.login,
            "Codex's own login, read at the first request"
        );
        assert_eq!(
            ids(&waiting),
            ["codex/gpt-5.5", "codex/gpt-chat-only", "codex/gpt-lite"]
        );
        assert!(waiting.pending_login().is_some());
        let model = waiting.model("codex/gpt-5.5").unwrap();
        let Routing::Blocked(reason) = providers.route_codex(
            &environment,
            SessionId::new(),
            &waiting,
            model,
            &ChatModelPreferences::default(),
            ContextOverrides::default(),
        ) else {
            panic!("a login still to read routes nothing");
        };
        assert!(
            reason.starts_with("provider_unavailable: codex.needs_codex_login."),
            "{reason}"
        );
        providers.prepare_codex(&environment, &settings, 0).await;
        let failed = providers.codex(&environment, &settings, 0);
        let status = failed.status();
        assert_eq!(status.code, "codex.pipe_daemon_not_running", "{status:?}");
        assert!(failed.pending_login().is_none());
        // Under auto a daemon that isn't running hides Codex.
        let auto = providers.codex(&environment, &enabled(ProviderEnabled::Auto), 1);
        assert!(auto.is_disabled());
    }

    #[test]
    fn a_login_the_pipe_reads_as_signed_out_or_elsewhere_keeps_eps_guidance() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state");
        let environment = configured(root.path(), "", &chatgpt_catalog());
        let signed_out = piped(
            &state,
            Some(DaemonPresence::Running),
            Some(Login::Read(None)),
        );
        let status = signed_out
            .codex(&environment, &enabled(ProviderEnabled::On), 0)
            .status();
        assert_eq!(status.code, "codex.not_logged_in");
        assert!(status.transport.is_none());
        let bedrock = piped(
            &state,
            Some(DaemonPresence::Running),
            Some(Login::Read(Some(AccountSummary {
                kind: AccountKind::AmazonBedrock,
                plan_type: None,
            }))),
        );
        let status = bedrock
            .codex(&environment, &enabled(ProviderEnabled::On), 0)
            .status();
        assert_eq!(status.code, "codex.cloud_provider");
        assert_eq!(status.state, ProviderState::Unavailable);
    }

    /// A `codex` file on the returned `PATH`, which nothing runs: the
    /// spawners under test answer for it.
    /// A listing never waits long for a slow `codex`: with `codex
    /// --version` still running after [`super::super::profile::RESOLVE_WAIT`],
    /// Codex shows the short checking state (hidden under `auto`) and the
    /// next look resolves again; a request for a Codex model waits for the
    /// answer.
    #[test]
    fn a_slow_codex_leaves_a_listing_checking_and_a_request_waits() {
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let program = bin.join("codex");
        std::fs::write(
            &program,
            "#!/bin/sh
sleep 2
echo 'codex-cli 0.177.3'
",
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let home = root.path().join("codex");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join("config.toml"), GATEWAY).unwrap();
        let environment = ChatEnvironment::stored(
            EnvironmentId::new(),
            root.path().to_owned(),
            [
                ("CODEX_HOME", home.to_str().unwrap()),
                ("PATH", &format!("{}:/usr/bin:/bin", bin.to_str().unwrap())),
                ("GATEWAY_KEY", BEARER),
            ]
            .into_iter()
            .map(|(name, value)| (OsString::from(name), OsString::from(value)))
            .collect(),
        );
        let providers = ExternalProviders::default();
        let started = Instant::now();
        let listed = providers.codex(&environment, &enabled(ProviderEnabled::Auto), 0);
        assert!(started.elapsed() < Duration::from_millis(1_800));
        assert!(listed.pending);
        assert!(listed.is_disabled());
        assert!(listed.status().is_checking());
        // Under `on` it is a short state, not a failure.
        let on = providers.codex(&environment, &enabled(ProviderEnabled::On), 1);
        assert_eq!(on.status().state, ProviderState::Unavailable);
        assert!(on.status().is_checking());
        assert!(started.elapsed() < Duration::from_millis(2_800));
        // A request waits for the answer, which is final.
        let settled =
            providers.codex_within(&environment, &enabled(ProviderEnabled::Auto), 0, None);
        assert!(!settled.pending);
        assert!(!settled.status().is_checking(), "{:?}", settled.status());
    }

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

    /// A bounded spawner leaves a slow query running on its own thread and
    /// says so; the run's answer is there for the next call, without a
    /// second run.
    #[test]
    fn a_bounded_query_goes_on_without_a_slow_answer_and_finds_it_later() {
        let root = tempfile::tempdir().unwrap();
        let (_, env) = fake_codex(root.path());
        let counting = Arc::new(Counting {
            delay: Duration::from_millis(400),
            ..Counting::new(Ok(output()))
        });
        let statics = CodexStatics::default();
        let started = Instant::now();
        let bounded = CachingSpawner::bounded(
            Arc::clone(&counting) as super::super::profile::SharedSpawner,
            &statics,
            Some(Duration::from_millis(50)),
        );
        assert_eq!(
            bounded.run(CliQuery::CodexVersion, &env),
            Err(SpawnError::TimedOut)
        );
        assert!(bounded.pending());
        assert!(started.elapsed() < Duration::from_millis(300));
        // An unbounded call waits for the same run.
        let waiting = CachingSpawner::bounded(
            Arc::clone(&counting) as super::super::profile::SharedSpawner,
            &statics,
            None,
        );
        assert_eq!(waiting.run(CliQuery::CodexVersion, &env), Ok(output()));
        assert!(!waiting.pending());
        let later = CachingSpawner::bounded(
            Arc::clone(&counting) as super::super::profile::SharedSpawner,
            &statics,
            Some(Duration::ZERO),
        );
        assert_eq!(later.run(CliQuery::CodexVersion, &env), Ok(output()));
        assert_eq!(counting.runs(), 1);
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
