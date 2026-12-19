//! The codex-pipe provider (CP §4.2-§4.5, §5): one model step in the
//! user's Codex app-server daemon, on the chat's session thread when it can
//! be continued, else on a fresh ephemeral thread.

use super::{
    audit::{self, Scaffold},
    calibrate::CalibrationTarget,
    catalog::{CatalogFile, create_private_dir},
    encode::{self, ImageDetail},
    pipe::{self, Busy, CodexPipe, Live, PipeNotice, StepGuard},
    project::{self, MAX_ITEM_BYTES, Projected},
    session::{Controls, LiveThread, Plan, Session, TurnState, plan, watch},
    stream::{
        self, CodexPipeStream, Ending, PURITY, Park, StepSetup, StripRetry, ThreadUse, is_echo_turn,
    },
};
use crate::{
    CompletionRequest, ErrorKind, ModelError, Result, StreamLimits, TransientCause,
    external::http::{EndpointKey, IDLE_READ_TIMEOUT},
    vision::ImageTokenProfile,
    wire::{
        responses::{
            request::{MAX_INPUT_ITEMS, RequestPlan, count_items},
            sse::EventMapper,
        },
        seals::SealMemory,
    },
};
use quip_codex_pipe::{
    Connection, Error as PipeError, ServiceTier, ThreadConfig, ThreadEvent, ThreadEvents,
    ThreadNotification, ThreadStart, ThreadStarted, TurnId, daemon_text,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::VecDeque,
    fmt,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

/// Codex 0.175's built-in provider ids. Codex refuses per-thread overrides
/// of their settings, so a thread on one of them gets no retry overrides
/// (CP §4.3, §11.2).
pub const BUILT_IN_PROVIDERS: [&str; 6] = [
    "openai",
    "amazon-bedrock",
    "amazon-bedrock-runtime",
    "gcp",
    "ollama",
    "lmstudio",
];

/// The instruction files a pipe thread may load: the global AGENTS.md
/// under `CODEX_HOME`, which Codex sends unconditionally (CP §9.3).
pub const GLOBAL_INSTRUCTIONS: [&str; 2] = ["AGENTS.md", "AGENTS.override.md"];

/// How long the pre-flight echoes may take after the last inject answer
/// (CP §8.2).
pub const ECHO_WAIT: Duration = Duration::from_secs(5);

/// The per-route choices a pipe provider is built with.
#[derive(Clone, Debug)]
pub struct CodexPipeSettings {
    /// The model's slug.
    pub model: String,
    /// The Codex provider id EP resolved; Codex checks it against its own
    /// configuration.
    pub provider_id: String,
    /// Destination key for a gateway also resolved by the direct client.
    /// Used locally for seal and thread isolation, never sent to Codex.
    pub gateway: Option<EndpointKey>,
    /// Whether the provider is one of Codex's built-in ones
    /// ([`BUILT_IN_PROVIDERS`]), whose retries can't be turned off per
    /// thread.
    pub built_in: bool,
    /// `model_reasoning_effort`, per thread.
    pub effort: Option<String>,
    /// `model_reasoning_summary`, per thread.
    pub summary: Option<String>,
    /// `model_verbosity`, per thread.
    pub verbosity: Option<String>,
    pub service_tier: ServiceTier,
    /// Whether the model takes images.
    pub images: bool,
    /// The pure catalog ([`super::PureCatalog::write`]), which every thread
    /// gets as `model_catalog_json`. A step for a model it doesn't list is
    /// refused before anything reaches the daemon.
    pub catalog: CatalogFile,
    /// The MCP servers the user's Codex configuration defines, turned off
    /// for the thread.
    pub disabled_mcp_servers: Vec<String>,
    pub limits: StreamLimits,
    /// The id messages from this route carry, such as `codex/gpt-5.5`; the
    /// slug when `None`.
    pub id: Option<String>,
    /// The chat's rejected seals; `None` keeps none across requests.
    pub seals: Option<Arc<SealMemory>>,
    /// The chat's key, and branch's, for its session thread (CP §5.1): the
    /// steps of one key continue one thread while its history only grows.
    /// `None`, or a pipe with session threads off, runs each step on a
    /// fresh thread released when the step ends (CP §5.5).
    pub session: Option<String>,
    /// The watchdog's budget for a step's first event after `turn/start` or
    /// the last answer, and between events (CP §8.2): the direct path's
    /// idle timeout by default.
    pub stream_idle: Duration,
    /// Whether a step's stream reports the pipe's queued notices as its
    /// first events ([`crate::ModelEvent::Notice`]), handing each out once;
    /// off, they wait for [`super::CodexPipe::take_notices`].
    pub report_notices: bool,
    /// The `PATH` this route's steps look for `codex` on when they
    /// calibrate (CP §12.2): the chat's snapshot of it. `None` takes
    /// [`super::PipeOptions::codex_path`]. It is the route's, not the
    /// pipe's, so chats with different `PATH`s share one pipe.
    pub codex_path: Option<std::ffi::OsString>,
}

impl CodexPipeSettings {
    /// Settings for `model` on `provider_id` with the pure catalog `catalog`,
    /// with no effort, summary or verbosity set, the service tier cleared,
    /// images on and no session key.
    pub fn new(
        model: impl Into<String>,
        provider_id: impl Into<String>,
        catalog: CatalogFile,
    ) -> Self {
        let provider_id = provider_id.into();
        Self {
            model: model.into(),
            built_in: BUILT_IN_PROVIDERS.contains(&provider_id.as_str()),
            provider_id,
            gateway: None,
            effort: None,
            summary: None,
            verbosity: None,
            service_tier: ServiceTier::Clear,
            images: true,
            catalog,
            disabled_mcp_servers: Vec::new(),
            limits: StreamLimits::default(),
            id: None,
            seals: None,
            session: None,
            stream_idle: IDLE_READ_TIMEOUT,
            report_notices: false,
            codex_path: None,
        }
    }
}

/// Runs model steps through the user's Codex daemon. Clones share the
/// connection and the session threads.
#[derive(Clone)]
pub struct CodexPipeProvider {
    pipe: Arc<CodexPipe>,
    settings: CodexPipeSettings,
    endpoint: EndpointKey,
}

impl fmt::Debug for CodexPipeProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CodexPipeProvider")
            .field("model", &self.settings.model)
            .field("provider_id", &self.settings.provider_id)
            .field("endpoint", &self.endpoint)
            .finish_non_exhaustive()
    }
}

/// What a step sends besides the items.
struct Step {
    projected: Projected,
    declared: Vec<String>,
    controls: Controls,
    live: Live,
    guard: StepGuard,
    retry: Option<Box<StripRetry>>,
    /// Codex refuses raw events and calibration allowed the degrade path
    /// (CP §12.4).
    degraded: bool,
}

impl CodexPipeProvider {
    pub fn new(pipe: Arc<CodexPipe>, settings: CodexPipeSettings) -> Self {
        let mut endpoint = EndpointKey::codex_pipe(pipe.codex_home(), &settings.provider_id);
        if let Some(gateway) = &settings.gateway {
            endpoint = endpoint.for_gateway(gateway);
        }
        Self {
            pipe,
            settings,
            endpoint,
        }
    }

    /// The same pipe with other per-route settings.
    pub fn with_settings(&self, settings: CodexPipeSettings) -> Self {
        Self::new(Arc::clone(&self.pipe), settings)
    }

    pub fn settings(&self) -> &CodexPipeSettings {
        &self.settings
    }

    pub fn model(&self) -> &str {
        &self.settings.model
    }

    pub fn pipe(&self) -> &Arc<CodexPipe> {
        &self.pipe
    }

    /// The key the pipe's seals carry (CP §6.3).
    pub fn endpoint_key(&self) -> &EndpointKey {
        &self.endpoint
    }

    /// How the model's images are charged: as the API charges them at the
    /// detail Codex sends them ([`Self::image_detail`]).
    pub fn image_tokens(&self) -> ImageTokenProfile {
        self.image_detail().token_profile()
    }

    /// The detail Codex prepares the model's images at, by its pure catalog
    /// entry (CP §6.4): original for a model on the Responses Lite shape or
    /// one that supports original detail, else high.
    pub fn image_detail(&self) -> ImageDetail {
        self.settings.catalog.image_detail(&self.settings.model)
    }

    pub(crate) fn plan(&self) -> RequestPlan<'_> {
        self.plan_stripped(false)
    }

    /// The plan, with every seal left out when `strip_seals`.
    fn plan_stripped(&self, strip_seals: bool) -> RequestPlan<'_> {
        let settings = &self.settings;
        RequestPlan {
            model: &settings.model,
            endpoint: &self.endpoint,
            effort: settings.effort.as_deref(),
            summary: settings.summary.as_deref(),
            verbosity: settings.verbosity.as_deref(),
            prompt_cache_key: None,
            strip_seals,
            seals: settings.seals.as_deref(),
            images: settings.images,
            limits: &settings.limits,
        }
    }

    /// How many history items the step would inject, for the item trigger
    /// of compaction (EP §7.4).
    pub fn count_items(&self, request: &CompletionRequest) -> usize {
        count_items(request, &self.plan())
    }

    /// Projects `request` without touching the daemon: the thread's base
    /// instructions, its tools and the history items.
    pub fn project(&self, request: &CompletionRequest) -> Result<Projected> {
        project::project(request, &self.plan())
    }

    fn thread_start(&self, projected: &Projected, cwd: PathBuf, raw_events: bool) -> ThreadStart {
        let settings = &self.settings;
        ThreadStart {
            model: settings.model.clone(),
            model_provider: settings.provider_id.clone(),
            cwd,
            base_instructions: projected.base_instructions.clone(),
            service_tier: settings.service_tier.clone(),
            tools: projected.tools.clone(),
            config: ThreadConfig {
                model_catalog: Some(settings.catalog.path().to_owned()),
                reasoning_effort: settings.effort.clone(),
                reasoning_summary: settings.summary.clone(),
                verbosity: settings.verbosity.clone(),
                disabled_mcp_servers: self.disabled_servers(),
                custom_provider: (!settings.built_in).then(|| settings.provider_id.clone()),
            },
            raw_events,
        }
    }

    /// The MCP servers a thread turns off: the route's, and those the pipe
    /// found starting although the route didn't name them (CP §12.1). A
    /// name no thread's config can address ([`quip_codex_pipe::addressable`])
    /// is left out: should that server start for a thread, the step fails
    /// as impure.
    fn disabled_servers(&self) -> Vec<String> {
        let mut servers: Vec<String> = self
            .settings
            .disabled_mcp_servers
            .iter()
            .filter(|name| quip_codex_pipe::addressable(name))
            .cloned()
            .collect();
        servers.extend(self.pipe.inner.extra_disabled());
        servers.sort();
        servers.dedup();
        servers
    }

    /// `thread/start`'s refusal as a model error. A refusal of an
    /// experimental field the pipe relies on is drift (CP §12.4):
    /// `experimentalRawEvents` may take the degrade path, `dynamicTools` or
    /// `environments` blocks the version; and so is an unknown method.
    fn start_refused(&self, error: PipeError) -> Opening {
        if let PipeError::Rpc { code, message, .. } = &error {
            let experimental = *code == -32600 && message.contains("experimentalApi");
            if experimental && message.contains("experimentalRawEvents") {
                return Opening::RawEventsRefused;
            }
            if experimental || *code == -32601 {
                self.pipe.inner.drift();
                return Opening::Failed(pipe::version_blocked(
                    "Codex refused a thread/start field the Codex pipe relies on; this Codex version isn't one the pipe can use".into(),
                ));
            }
        }
        Opening::Failed(pipe_error(error))
    }

    /// What calibration runs with for this route (CP §12.2).
    fn target(&self) -> CalibrationTarget<'_> {
        CalibrationTarget {
            catalog: self.settings.catalog.path(),
            model: &self.settings.model,
            lite: self.settings.catalog.lite(&self.settings.model),
            original_detail: self.settings.catalog.original_detail(&self.settings.model),
            client_version: self.pipe.inner.client_version(),
        }
    }

    /// What a fresh thread's echoes must start with (CP §12.1).
    fn scaffold<'p>(&self, projected: &'p Projected, started: &ThreadStarted) -> Scaffold<'p> {
        let mut tools: Vec<String> = projected
            .tools
            .tools()
            .iter()
            .map(|tool| tool.name.clone())
            .collect();
        tools.sort();
        Scaffold {
            base_instructions: &projected.base_instructions,
            tools,
            in_history: audit::tools_in_history(
                self.settings.catalog.lite(&self.settings.model),
                &self.settings.provider_id,
            ),
            agents: !started.instruction_sources.is_empty(),
        }
    }

    /// Everything besides the history that the thread was started with or
    /// that shapes its requests (CP §5.1): a session continues only while
    /// this is unchanged. The daemon's user agent stands for its version.
    fn controls(&self, projected: &Projected, connection: &Connection) -> Controls {
        let settings = &self.settings;
        let fields = json!({
            "model": settings.model,
            "provider": settings.provider_id,
            "endpoint": self.endpoint.as_str(),
            "built_in": settings.built_in,
            "effort": settings.effort,
            "summary": settings.summary,
            "verbosity": settings.verbosity,
            "service_tier": format!("{:?}", settings.service_tier),
            "images": settings.images,
            "base_instructions": projected.base_instructions,
            "tools": projected.tools,
            "catalog": settings.catalog.path(),
            "disabled_mcp_servers": self.disabled_servers(),
            "codex": connection.info().user_agent,
        });
        let digest = Sha256::digest(fields.to_string().as_bytes());
        Controls(digest.iter().map(|byte| format!("{byte:02x}")).collect())
    }

    /// Runs one step (CP §4.5, §5). With a session key, the chat's parked
    /// thread is continued when the history extends what it holds and the
    /// controls are unchanged: new items are injected and a turn started,
    /// or the held calls are answered, after injecting any queued messages.
    /// Otherwise the parked thread is released and the step starts a fresh
    /// one: `thread/start` with Quip's prompt and tools and the overrides,
    /// the checks on its answer, a lease, the history injected in frames of
    /// at most 8 MiB, the wait, at most [`ECHO_WAIT`], for the echo of the
    /// last injected item, then `turn/start` with empty input. Each request
    /// to the daemon has [`super::PipeOptions::rpc_watchdog`].
    ///
    /// The returned stream holds the thread. Ending it parks a session
    /// thread for the chat's next step when it can be kept, else releases
    /// it; dropping it releases it. A model the pure catalog doesn't list,
    /// an item over 12 MiB, a request over the API's input item cap, an
    /// image Codex couldn't read, or a call without its output fails before
    /// anything reaches the daemon; images are fitted to Codex's limits
    /// first ([`super::fit_images`]).
    ///
    /// Dropping this future releases whatever it started: a thread whose
    /// start is answered later, and a turn whose start is.
    pub async fn stream(&self, request: CompletionRequest) -> Result<CodexPipeStream> {
        self.stream_with(request, false, &mut |_| {}).await
    }

    /// As [`Self::stream`], reporting a version check that lasts past the
    /// preview grace period. The callback receives true while waiting and
    /// false when the check ends, including on a refusal. Dropping this
    /// future cancels the check and its progress together.
    pub async fn stream_with_version_wait(
        &self,
        request: CompletionRequest,
        mut waiting: impl FnMut(bool) + Send,
    ) -> Result<CodexPipeStream> {
        self.stream_with(request, false, &mut waiting).await
    }

    async fn version_check(
        &self,
        live: &Live,
        waiting: &mut (dyn FnMut(bool) + Send),
    ) -> Result<pipe::GateRun> {
        let check =
            self.pipe
                .inner
                .check_version(live, self.target(), self.settings.codex_path.as_deref());
        tokio::pin!(check);
        tokio::select! {
            biased;
            result = &mut check => return result,
            () = tokio::time::sleep(Duration::from_millis(quip_types::TURN_WAIT_GRACE_MS)) => {}
        }
        waiting(true);
        let result = check.await;
        waiting(false);
        result
    }

    /// [`Self::stream`], with every seal left out when `strip_seals`: the
    /// retry of a bad request about replayed reasoning (CP §6.3).
    pub(crate) async fn stream_with(
        &self,
        request: CompletionRequest,
        strip_seals: bool,
        waiting: &mut (dyn FnMut(bool) + Send),
    ) -> Result<CodexPipeStream> {
        if !self.settings.catalog.lists(&self.settings.model) {
            return Err(unlisted(&self.settings.model));
        }
        self.settings.catalog.restore().map_err(|_| {
            ModelError::new(
                ErrorKind::Unsupported,
                "Quip couldn't write the pure Codex catalog for its pipe thread in its state directory",
            )
        })?;
        let mut projected = project::project(&request, &self.plan_stripped(strip_seals))?;
        // A step that replays seals keeps its request, to retry it once
        // without them on a bad request about them.
        let retry = (projected.carries_seals && !strip_seals).then(|| {
            Box::new(StripRetry {
                provider: self.clone(),
                request: request.clone(),
                seals: projected.seals.clone(),
            })
        });
        encode::fit_images(&mut projected.items, self.image_detail())?;
        encode::check_pairs(&projected.items)?;
        let declared: Vec<String> = request.tools.iter().map(|tool| tool.name.clone()).collect();
        if projected.items.len() > MAX_INPUT_ITEMS {
            return Err(ModelError {
                provider_code: Some("too_many_input_items".into()),
                ..ModelError::new(
                    ErrorKind::ContextOverflow,
                    format!(
                        "The conversation has {} input items; the Responses API takes at most {MAX_INPUT_ITEMS}",
                        projected.items.len()
                    ),
                )
            });
        }
        let items = std::mem::take(&mut projected.items);
        let sizes = project::measure(&items);
        project::check_items(&items, &sizes, MAX_ITEM_BYTES)?;
        let cwd = self.pipe.neutral_dir();
        create_private_dir(&cwd).map_err(|_| {
            ModelError::new(
                ErrorKind::Unsupported,
                "Quip couldn't create the Codex pipe's working directory in its state directory",
            )
        })?;

        let inner = &self.pipe.inner;
        let guard = inner.begin_step();
        let (live, _) = inner.connection().await.map_err(pipe_error)?;
        let run = self.version_check(&live, waiting).await?;
        let degraded = run.raw_events == Some(false);
        let controls = self.controls(&projected, &live.connection);
        let step = Step {
            projected,
            declared,
            controls,
            live,
            guard,
            retry,
            degraded,
        };
        let key = self
            .settings
            .session
            .as_deref()
            .filter(|_| inner.options.session_threads);
        // `None` when another step of the chat holds its key: this one runs
        // on a thread of its own.
        let checkout = key.and_then(|key| inner.checkout(key));
        let (busy, used) = match checkout {
            Some((busy, Some(mut session))) => {
                match continuation(&mut session, &step, &items) {
                    Ok(plan) => return self.resume(step, session, plan, items, &sizes, busy).await,
                    // Dropping the session releases its thread.
                    Err(reason) => (Some(busy), ThreadUse::Replaced(reason)),
                }
            }
            Some((busy, None)) => (Some(busy), ThreadUse::Fresh),
            None => (None, ThreadUse::PerStep),
        };
        // Over the cap with every live thread busy, the step's thread is
        // released when it ends (CP §5.5).
        let busy = busy.filter(|_| inner.make_room());
        let used = if busy.is_some() {
            used
        } else {
            ThreadUse::PerStep
        };
        self.fresh(step, items, &sizes, cwd, (busy, used), waiting)
            .await
    }

    /// A step on a fresh thread. An MCP server that reports starting for
    /// the thread before its turn, and that the route's list didn't name,
    /// is turned off for the pipe's threads and the step retried once on
    /// another fresh thread (CP §12.1).
    async fn fresh(
        &self,
        mut step: Step,
        items: Vec<Value>,
        sizes: &[usize],
        cwd: PathBuf,
        (busy, used): (Option<Busy>, ThreadUse),
        waiting: &mut (dyn FnMut(bool) + Send),
    ) -> Result<CodexPipeStream> {
        let mut retried = false;
        let mut degraded = step.degraded;
        let (thread, turn_id, queued, echoes) = loop {
            match self.open(&step, &items, sizes, &cwd, degraded).await {
                Ok(opened) => break opened,
                Err(Opening::RawEventsRefused) if !degraded => {
                    // Codex stopped taking raw events: drift. Calibration
                    // decides whether the degrade path is allowed (CP
                    // §12.4).
                    self.pipe.inner.drift();
                    let run = self.version_check(&step.live, waiting).await?;
                    if run.raw_events != Some(false) {
                        return Err(pipe::version_blocked(
                            "Codex refused raw events, and Quip couldn't calibrate this Codex version to run without them, so the Codex pipe won't use it".into(),
                        ));
                    }
                    degraded = true;
                }
                Err(Opening::RawEventsRefused) => {
                    return Err(pipe::version_blocked(
                        "Codex refused a thread without raw events".into(),
                    ));
                }
                Err(Opening::Mcp(name)) if !quip_codex_pipe::addressable(&name) => {
                    return Err(stream::purity(
                        "an MCP server starting for the thread that a thread's config can't turn off",
                    ));
                }
                Err(Opening::Mcp(name))
                    if !retried
                        && !self.settings.disabled_mcp_servers.contains(&name)
                        && self.pipe.inner.disable_mcp(&name) =>
                {
                    retried = true;
                }
                Err(Opening::Mcp(_)) => {
                    return Err(stream::purity("an MCP server starting for the thread"));
                }
                Err(Opening::Failed(error)) => return Err(error),
            }
        };
        step.degraded = degraded;
        if degraded && let Some(version) = step.live.connection.info().codex_version() {
            self.pipe.inner.notice(PipeNotice::Degraded {
                version: version.to_string(),
            });
        }
        let ending = match busy {
            Some(busy) => Ending::Park(Box::new(Park {
                busy,
                provider: self.clone(),
                controls: step.controls.clone(),
                epoch: step.live.epoch,
                history: items,
            })),
            None => Ending::Release,
        };
        Ok(self.started(
            step,
            thread,
            turn_id,
            queued,
            echoes,
            Vec::new(),
            ending,
            used,
        ))
    }

    /// Starts a fresh thread for `items`: `thread/start`, the checks on its
    /// answer, the lease, the history injected and audited, and
    /// `turn/start`.
    async fn open(
        &self,
        step: &Step,
        items: &[Value],
        sizes: &[usize],
        cwd: &Path,
        degraded: bool,
    ) -> std::result::Result<(LiveThread, TurnId, VecDeque<ThreadEvent>, usize), Opening> {
        let inner = &self.pipe.inner;
        let live = &step.live;
        let connection = &live.connection;
        let rpc = inner.options.rpc_watchdog;
        let (chunk_bytes, cap) = project::limits_for(connection.max_outbound_frame());
        let chunks = project::chunk(items.to_vec(), sizes, chunk_bytes, cap)?;
        let expected = Expected {
            model: &self.settings.model,
            provider: &self.settings.provider_id,
            effort: self.settings.effort.as_deref(),
            service_tier: &self.settings.service_tier,
            cwd,
            codex_home: self.pipe.codex_home(),
        };
        let params = self.thread_start(&step.projected, cwd.to_owned(), !degraded);
        let (started, route) = watch(
            connection,
            rpc,
            "thread/start request",
            connection.thread_start(params),
        )
        .await
        .map_err(|error| self.start_refused(error))?;
        // On a failure before the lease, dropping `route` releases the
        // thread; after it, dropping the live thread does.
        if let Err(what) = check_started(&started, &expected) {
            return Err(stream::purity(what).into());
        }
        let lease = inner
            .leases()
            .and_then(|leases| leases.write(&live.socket, &started.thread_id, live.epoch))
            .map_err(|_| {
                ModelError::new(
                    ErrorKind::Unsupported,
                    "Quip couldn't write the Codex pipe's thread lease in its state directory",
                )
            })?;
        let mut thread = pipe::live_thread(inner, live, route, lease);
        let scaffold = self.scaffold(&step.projected, &started);
        let audit = (!degraded).then_some(&scaffold);
        let detail = self.image_detail();
        let injected = inject(&mut thread, chunks, rpc, audit, items, detail, degraded).await;
        if let Err(Opening::Failed(error)) = &injected
            && error.provider_code.as_deref() == Some(PURITY)
        {
            // The echoes showed Codex changed something: drift (CP §12.4).
            self.pipe.inner.drift();
        }
        let (queued, echoes) = injected?;
        let turn_id = start_turn(&mut thread, rpc).await?;
        Ok((thread, turn_id, queued, echoes))
    }

    /// A step on the chat's session thread, by `plan`.
    async fn resume(
        &self,
        step: Step,
        session: Session,
        plan: Plan,
        items: Vec<Value>,
        sizes: &[usize],
        busy: Busy,
    ) -> Result<CodexPipeStream> {
        let rpc = self.pipe.inner.options.rpc_watchdog;
        let Session {
            mut thread,
            mirror,
            turn,
            epoch,
            ..
        } = session;
        let held = mirror.len();
        let (chunk_bytes, cap) = project::limits_for(thread.connection().max_outbound_frame());
        let (turn_id, queued, echoes, expected) = match (plan, turn) {
            (Plan::Inject(new), TurnState::Idle) => {
                let sent = new.clone();
                let chunks = project::chunk(new, &sizes[held..], chunk_bytes, cap)?;
                let detail = self.image_detail();
                let (queued, echoes) =
                    inject(&mut thread, chunks, rpc, None, &sent, detail, step.degraded)
                        .await
                        .map_err(Opening::into_error)?;
                let turn_id = start_turn(&mut thread, rpc).await?;
                (turn_id, queued, echoes, Vec::new())
            }
            (Plan::Answer { steering, answers }, TurnState::Held { turn_id, .. }) => {
                // Queued on the open turn: Codex records them after the
                // outputs, when it samples (CP §5.3).
                let steered = steering.len();
                let chunks =
                    project::chunk(steering, &sizes[items.len() - steered..], chunk_bytes, cap)?;
                let connection = Arc::clone(thread.connection());
                for chunk in chunks {
                    watch(
                        &connection,
                        rpc,
                        "thread/inject_items request",
                        connection.inject_items(thread.thread_id(), chunk),
                    )
                    .await
                    .map_err(pipe_error)?;
                }
                for (call, answer) in &answers {
                    connection
                        .answer_tool_call(&call.request_id, answer)
                        .map_err(pipe_error)?;
                }
                // Codex's copies of the outputs and the queued messages.
                (turn_id, VecDeque::new(), 0, items[held..].to_vec())
            }
            // `plan` matches the turn's state.
            _ => return Err(stream::purity("a session thread in an unexpected state")),
        };
        let ending = Ending::Park(Box::new(Park {
            busy,
            provider: self.clone(),
            controls: step.controls.clone(),
            epoch,
            history: items,
        }));
        Ok(self.started(
            step,
            thread,
            turn_id,
            queued,
            echoes,
            expected,
            ending,
            ThreadUse::Continued,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn started(
        &self,
        step: Step,
        thread: LiveThread,
        turn_id: TurnId,
        queued: VecDeque<ThreadEvent>,
        echoes: usize,
        expected: Vec<Value>,
        ending: Ending,
        used: ThreadUse,
    ) -> CodexPipeStream {
        let mapper = EventMapper::new(
            &self.settings.model,
            self.endpoint.clone(),
            self.settings.limits.clone(),
        );
        CodexPipeStream::new(StepSetup {
            thread,
            endpoint: self.endpoint.clone(),
            model: self.settings.model.clone(),
            turn_id,
            mapper,
            limits: self.settings.limits.clone(),
            queued,
            echoes,
            declared: step.declared,
            expected,
            idle: self.settings.stream_idle,
            ending,
            step: step.guard,
            used,
            retry: step.retry,
            degraded: step.degraded,
            notices: self.settings.report_notices,
        })
    }
}

/// How the chat's parked session continues with the history `items`, or
/// why it can't (CP §5.2): the connection it was started on must still be
/// the pipe's, the controls unchanged, nothing must have happened on the
/// thread while it waited, and the history must extend what it holds.
fn continuation(
    session: &mut Session,
    step: &Step,
    items: &[Value],
) -> std::result::Result<Plan, &'static str> {
    if session.epoch != step.live.epoch {
        return Err("the connection to Codex's daemon was reopened");
    }
    if session.controls != step.controls {
        return Err("the model, prompt, tools or settings changed");
    }
    session.thread.drain_parked()?;
    match plan(&session.mirror, &session.turn, items) {
        Plan::Fresh(reason) => Err(reason),
        plan => Ok(plan),
    }
}

/// Why a fresh thread didn't reach its turn.
enum Opening {
    /// An MCP server reported starting for the thread, by name.
    Mcp(String),
    /// `thread/start` refused `experimentalRawEvents` (CP §12.4).
    RawEventsRefused,
    Failed(ModelError),
}

impl Opening {
    fn into_error(self) -> ModelError {
        match self {
            Self::Mcp(_) => stream::purity("an MCP server starting for the thread"),
            Self::RawEventsRefused => pipe::version_blocked("Codex refused raw events".into()),
            Self::Failed(error) => error,
        }
    }
}

impl From<ModelError> for Opening {
    fn from(error: ModelError) -> Self {
        Self::Failed(error)
    }
}

/// Injects `chunks` in order, waits for their echoes ([`preflight`]) and
/// audits them against `sent`, after a fresh thread's `scaffold`, with its
/// images prepared at `detail` (CP §12.1): on any difference the step fails
/// before `turn/start`.
async fn inject(
    thread: &mut LiveThread,
    chunks: Vec<Vec<Value>>,
    rpc: Duration,
    scaffold: Option<&Scaffold<'_>>,
    sent: &[Value],
    detail: ImageDetail,
    degraded: bool,
) -> std::result::Result<(VecDeque<ThreadEvent>, usize), Opening> {
    let connection = Arc::clone(thread.connection());
    let injected: usize = chunks.iter().map(Vec::len).sum();
    let expected = scaffold.map_or(0, Scaffold::len) + injected;
    for chunk in chunks {
        watch(
            &connection,
            rpc,
            "thread/inject_items request",
            connection.inject_items(thread.thread_id(), chunk),
        )
        .await
        .map_err(pipe_error)?;
    }
    if degraded {
        // Without raw events Codex echoes nothing: calibration's request
        // captures stand in for the audit (CP §12.4). Only an MCP server
        // starting meanwhile can still be seen.
        let (queued, _) = preflight(thread.route(), 0).await?;
        return Ok((queued, 0));
    }
    let (queued, echoes) = preflight(thread.route(), expected).await?;
    if injected == 0 {
        // Nothing was injected, so Codex echoed nothing to check.
        return Err(stream::purity("a step with no history to check").into());
    }
    audit::audit(&echoes, scaffold, sent, detail).map_err(stream::purity)?;
    Ok((queued, echoes.len()))
}

/// `turn/start` on `thread`, recorded in its lease.
async fn start_turn(thread: &mut LiveThread, rpc: Duration) -> Result<TurnId> {
    let connection = Arc::clone(thread.connection());
    let turn_id = watch(
        &connection,
        rpc,
        "turn/start request",
        connection.turn_start(thread.thread_id()),
    )
    .await
    .map_err(pipe_error)?;
    thread.set_turn(Some(turn_id.clone()));
    Ok(turn_id)
}

/// What the thread reports between the last inject answer and
/// `turn/start` (CP §4.5 step 3, §12.1). Codex echoes a fresh thread's
/// scaffold and then each injected item, in order, with turn ids starting
/// [`super::ECHO_TURN_PREFIX`]; the step waits, at most [`ECHO_WAIT`], for
/// the `expected` echoes, the scaffold's ([`Scaffold::len`]) and the
/// injected items', then takes whatever else has already arrived. An MCP
/// server that reports starting for the thread meanwhile would put its
/// tools in the request, so it ends the wait ([`Opening::Mcp`]); a wait
/// that runs out with no echo at all fails the step as impure (CP §12.4),
/// and one with fewer than expected leaves the audit to name what is
/// missing. Returns the other events, for the stream, and the echoes, for
/// the audit.
///
/// A server whose status arrives only after `turn/start` still costs the
/// request: the stream fails the step as impure once it sees the status.
async fn preflight(
    route: &mut ThreadEvents,
    expected: usize,
) -> std::result::Result<(VecDeque<ThreadEvent>, Vec<Value>), Opening> {
    let mut queued = VecDeque::new();
    let mut echoes = Vec::new();
    let deadline = tokio::time::Instant::now() + ECHO_WAIT;
    loop {
        let event = if echoes.len() < expected {
            match tokio::time::timeout_at(deadline, route.recv()).await {
                Ok(Some(event)) => event,
                Ok(None) => return Err(stream::closed(false).into()),
                Err(_) if !echoes.is_empty() => break,
                Err(_) => {
                    return Err(stream::purity("no pre-flight echo of the injected history").into());
                }
            }
        } else {
            // Whatever else has already arrived.
            match route.try_recv() {
                Some(event) => event,
                None => break,
            }
        };
        match &event {
            ThreadEvent::Notification(ThreadNotification::McpServerStartup { name, .. }) => {
                return Err(Opening::Mcp(name.clone()));
            }
            ThreadEvent::Notification(ThreadNotification::RawItemCompleted { turn_id, item })
                if is_echo_turn(turn_id) =>
            {
                echoes.push(item.clone());
            }
            ThreadEvent::Closed(reason) => {
                return Err(stream::connection_lost(*reason, false).into());
            }
            _ => queued.push_back(event),
        }
    }
    Ok((queued, echoes))
}

/// A model the pure catalog has no entry for: Codex would run it on its own
/// catalog, with whatever tools, truncation and compaction that gives it.
fn unlisted(model: &str) -> ModelError {
    let model: String = model
        .chars()
        .filter(|c| !c.is_control())
        .take(128)
        .collect();
    ModelError {
        provider_code: Some(PURITY.into()),
        ..ModelError::new(
            ErrorKind::Refused,
            format!(
                "Quip's pure Codex catalog has no entry for {model}, so the Codex pipe won't start a thread for it"
            ),
        )
    }
}

/// What `thread/start` asked for, for the checks on its answer.
#[derive(Clone, Copy, Debug)]
pub struct Expected<'a> {
    pub model: &'a str,
    pub provider: &'a str,
    pub effort: Option<&'a str>,
    pub service_tier: &'a ServiceTier,
    pub cwd: &'a Path,
    pub codex_home: &'a Path,
}

/// CP §4.2's checks on `thread/start`'s answer. `Err` names what differs,
/// by kind, never by value.
pub fn check_started(
    started: &ThreadStarted,
    expected: &Expected<'_>,
) -> std::result::Result<(), &'static str> {
    let real = real_path;
    if !started.ephemeral {
        return Err("a thread that isn't ephemeral");
    }
    if started.model != expected.model {
        return Err("a thread on another model");
    }
    if started.model_provider != expected.provider {
        return Err("a thread on another Codex provider");
    }
    if let Some(effort) = expected.effort
        && started.reasoning_effort.as_deref() != Some(effort)
    {
        return Err("a thread with another reasoning effort");
    }
    let tier = started.service_tier.as_deref();
    let tier_ok = match expected.service_tier {
        ServiceTier::Clear => matches!(tier, None | Some("default")),
        ServiceTier::Inherit => true,
        ServiceTier::Named(name) => tier == Some(name.as_str()),
    };
    if !tier_ok {
        return Err("a thread with another service tier");
    }
    if started.approval_policy.as_deref() != Some("never") {
        return Err("a thread with another approval policy");
    }
    if started.sandbox != "readOnly" {
        return Err("a thread with another sandbox");
    }
    if real(&started.cwd) != real(expected.cwd) {
        return Err("a thread in another working directory");
    }
    let home = real(expected.codex_home);
    let allowed: Vec<PathBuf> = GLOBAL_INSTRUCTIONS
        .iter()
        .map(|name| home.join(name))
        .collect();
    if started.instruction_sources.len() > 1
        || started
            .instruction_sources
            .iter()
            .any(|source| !allowed.contains(&real(source)))
    {
        return Err("an instruction file other than the global AGENTS.md");
    }
    Ok(())
}

/// `path` with its symlinks resolved, as Codex reports paths: the whole
/// path when it exists, else its directory with the name appended.
fn real_path(path: &Path) -> PathBuf {
    if let Ok(real) = std::fs::canonicalize(path) {
        return real;
    }
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => std::fs::canonicalize(parent)
            .map(|parent| parent.join(name))
            .unwrap_or_else(|_| path.to_owned()),
        _ => path.to_owned(),
    }
}

/// The client's errors as model errors. Milestone C2 refines the classes
/// (CP §11.1). The daemon's own text in them is scrubbed of credential
/// shapes (EP §10.3); the client already does so, and this keeps it so for
/// an error built anywhere else.
fn pipe_error(error: PipeError) -> ModelError {
    let code = error.code().map(str::to_owned);
    let message = daemon_text(&error.to_string());
    let error_kind = match &error {
        PipeError::SocketUntrusted(_) | PipeError::HomeMismatch => {
            return ModelError {
                provider_code: code,
                ..ModelError::new(ErrorKind::Refused, message)
            };
        }
        PipeError::DaemonNotRunning => {
            return ModelError {
                provider_code: code,
                ..ModelError::new(ErrorKind::Transport, message)
            };
        }
        PipeError::Handshake | PipeError::Closed(_) => {
            return ModelError::transient(ErrorKind::Transport, message, TransientCause::Connect);
        }
        PipeError::Timeout(_) => {
            return ModelError::transient(ErrorKind::Transport, message, TransientCause::Timeout);
        }
        PipeError::Rpc { .. } if error.is_overloaded() => {
            return ModelError::transient(ErrorKind::Backend, message, TransientCause::ServerError);
        }
        PipeError::FrameTooLarge { .. } => ErrorKind::LimitExceeded,
        PipeError::Invalid(_) => ErrorKind::InvalidRequest,
        PipeError::Rpc { .. } => ErrorKind::Backend,
        PipeError::Malformed { .. } => ErrorKind::Protocol,
    };
    ModelError::new(error_kind, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_codex_pipe::ThreadId;

    fn started(home: &Path, cwd: &Path) -> ThreadStarted {
        ThreadStarted {
            thread_id: ThreadId::new("thr-1"),
            ephemeral: true,
            model: "gpt-test".into(),
            model_provider: "gw".into(),
            service_tier: None,
            cwd: cwd.to_owned(),
            instruction_sources: vec![home.join("AGENTS.md")],
            approval_policy: Some("never".into()),
            sandbox: "readOnly".into(),
            reasoning_effort: Some("low".into()),
        }
    }

    #[test]
    fn the_answer_must_match_what_was_asked() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().join("home");
        let cwd = directory.path().join("neutral");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        let tier = ServiceTier::Clear;
        let expected = Expected {
            model: "gpt-test",
            provider: "gw",
            effort: Some("low"),
            service_tier: &tier,
            cwd: &cwd,
            codex_home: &home,
        };
        assert_eq!(check_started(&started(&home, &cwd), &expected), Ok(()));
        // A symlinked home or cwd compares by real path, as Codex reports it.
        let link = directory.path().join("link");
        std::os::unix::fs::symlink(&cwd, &link).unwrap();
        assert_eq!(check_started(&started(&home, &link), &expected), Ok(()));
        let mut default_tier = started(&home, &cwd);
        default_tier.service_tier = Some("default".into());
        assert_eq!(check_started(&default_tier, &expected), Ok(()));
        let mut no_sources = started(&home, &cwd);
        no_sources.instruction_sources.clear();
        assert_eq!(check_started(&no_sources, &expected), Ok(()));

        type Change = fn(&mut ThreadStarted, &Path);
        let changes: [(Change, &str); 11] = [
            (|s, _| s.ephemeral = false, "a thread that isn't ephemeral"),
            (
                |s, _| s.model = "gpt-other".into(),
                "a thread on another model",
            ),
            (
                |s, _| s.model_provider = "openai".into(),
                "a thread on another Codex provider",
            ),
            (
                |s, _| s.reasoning_effort = Some("high".into()),
                "a thread with another reasoning effort",
            ),
            (
                |s, _| s.service_tier = Some("flex".into()),
                "a thread with another service tier",
            ),
            (
                |s, _| s.approval_policy = None,
                "a thread with another approval policy",
            ),
            (
                |s, _| s.sandbox = "workspaceWrite".into(),
                "a thread with another sandbox",
            ),
            (
                |s, home| s.cwd = home.to_owned(),
                "a thread in another working directory",
            ),
            (
                |s, home| s.instruction_sources = vec![home.join("project/AGENTS.md")],
                "an instruction file other than the global AGENTS.md",
            ),
            (
                |s, home| {
                    s.instruction_sources =
                        vec![home.join("AGENTS.md"), home.join("AGENTS.override.md")]
                },
                "an instruction file other than the global AGENTS.md",
            ),
            (
                |s, _| s.reasoning_effort = None,
                "a thread with another reasoning effort",
            ),
        ];
        for (change, what) in changes {
            let mut answer = started(&home, &cwd);
            change(&mut answer, &home);
            assert_eq!(check_started(&answer, &expected), Err(what));
        }
        // Without an effort asked for, Codex's own choice is fine; a named
        // tier must come back as named, and an inherited one is anything.
        let named = ServiceTier::Named("flex".into());
        let free = Expected {
            effort: None,
            service_tier: &named,
            ..expected
        };
        let mut flex = started(&home, &cwd);
        flex.reasoning_effort = Some("medium".into());
        flex.service_tier = Some("flex".into());
        assert_eq!(check_started(&flex, &free), Ok(()));
        flex.service_tier = None;
        assert!(check_started(&flex, &free).is_err());
        let inherit = ServiceTier::Inherit;
        let inherited = Expected {
            service_tier: &inherit,
            ..free
        };
        assert_eq!(check_started(&flex, &inherited), Ok(()));
    }

    #[test]
    fn client_errors_keep_their_codes_and_retry_only_what_can_pass() {
        let not_running = pipe_error(PipeError::DaemonNotRunning);
        assert_eq!(
            not_running.provider_code.as_deref(),
            Some("codex.pipe_daemon_not_running")
        );
        assert!(!not_running.is_transient());
        let untrusted = pipe_error(PipeError::HomeMismatch);
        assert_eq!(untrusted.kind, ErrorKind::Refused);
        assert_eq!(
            untrusted.provider_code.as_deref(),
            Some("codex.pipe_home_mismatch")
        );
        let closed = pipe_error(PipeError::Closed(quip_codex_pipe::CloseReason::Closed));
        assert_eq!(closed.transient, Some(TransientCause::Connect));
        let overloaded = pipe_error(PipeError::Rpc {
            method: "thread/start",
            code: PipeError::OVERLOADED,
            message: "busy".into(),
        });
        assert_eq!(overloaded.transient, Some(TransientCause::ServerError));
        let refused = pipe_error(PipeError::Rpc {
            method: "thread/start",
            code: -32600,
            message: "no".into(),
        });
        assert_eq!(refused.kind, ErrorKind::Backend);
        assert!(!refused.is_transient());
    }

    /// A configuration error from `thread/start` can quote the user's
    /// config, token lines included; neither its credential shapes nor its
    /// quoted source reach the model error (EP §10.3).
    #[test]
    fn daemon_error_text_loses_credentials() {
        let sentinels = [
            "sk-FAKESENTINEL0123456789abcdef",
            "FAKE-SENTINEL-TOKEN-0123456789",
            "eyJhbGciOiJub25lIn0.eyJzdWIiOiJmYWtlIn0.ZmFrZS1zaWc",
            "FAKE-QUERY-SENTINEL-0123",
            "opaque-fake-gateway-token",
        ];
        let message = format!(
            "failed to load configuration: TOML parse error at line 3, column 1\n  |\n\
             3 | experimental_bearer_token = \"{}\n  | ^\nBearer {} jwt {} \
             url https://gw.example/r?token={} next\n4 | other = \"{}\"",
            sentinels[0], sentinels[1], sentinels[2], sentinels[3], sentinels[4]
        );
        // Built here, as a caller outside the client could build it, and as
        // the client builds it.
        let errors = [
            pipe_error(PipeError::Rpc {
                method: "thread/start",
                code: -32600,
                message: message.clone(),
            }),
            pipe_error(PipeError::Invalid(message)),
        ];
        for error in errors {
            for sentinel in sentinels {
                assert!(!error.message.contains(sentinel), "{}", error.message);
            }
            assert!(
                error.message.contains("failed to load configuration"),
                "{}",
                error.message
            );
        }
    }

    fn catalog(directory: &Path, slugs: &[&str]) -> CatalogFile {
        let source = serde_json::json!({"models": [{"slug": "m"}, {"slug": "other"}]});
        super::super::PureCatalog::build(source.to_string().as_bytes(), slugs)
            .unwrap()
            .write(directory)
            .unwrap()
    }

    #[test]
    fn built_in_providers_get_no_retry_overrides() {
        let directory = tempfile::tempdir().unwrap();
        let catalog = catalog(directory.path(), &["m"]);
        assert!(CodexPipeSettings::new("m", "openai", catalog.clone()).built_in);
        assert!(!CodexPipeSettings::new("m", "codex-lb", catalog).built_in);
    }

    /// Without its model in the pure catalog, a step would run on Codex's
    /// own catalog, so it is refused before any connection.
    #[tokio::test]
    async fn a_model_the_pure_catalog_lacks_is_refused_before_connecting() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().join("home");
        let state = directory.path().join("state");
        let pipe = Arc::new(CodexPipe::new(&home, &state, "0.1.0-test"));
        for slugs in [&["other"][..], &["nothing-listed"]] {
            let file = catalog(&directory.path().join("catalog"), slugs);
            let provider =
                CodexPipeProvider::new(Arc::clone(&pipe), CodexPipeSettings::new("m", "gw", file));
            let request = CompletionRequest {
                messages: vec![crate::RequestMessage::user("hi")],
                ..CompletionRequest::default()
            };
            let error = provider.stream(request).await.unwrap_err();
            assert_eq!(error.kind, ErrorKind::Refused);
            assert_eq!(error.provider_code.as_deref(), Some(PURITY));
            assert!(error.message.contains("catalog"), "{}", error.message);
            // Nothing was created: not even the neutral directory.
            assert!(!state.exists());
        }
    }
}
