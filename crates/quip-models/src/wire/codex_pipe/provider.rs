//! The codex-pipe provider (CP §4.2-§4.5): one model step on a fresh
//! ephemeral thread in the user's Codex app-server daemon.

use super::{
    catalog::{CatalogFile, create_private_dir},
    project::{self, MAX_ITEM_BYTES, Projected},
    stream::{self, CodexPipeStream, PURITY, is_echo_turn},
};
use crate::{
    CompletionRequest, ErrorKind, ModelError, Result, StreamLimits, TransientCause,
    external::http::EndpointKey,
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
    ConnectOptions, Connection, Error as PipeError, ServiceTier, ThreadConfig, ThreadEvent,
    ThreadEvents, ThreadNotification, ThreadStart, ThreadStarted, daemon_text,
    socket::TrustedSocket,
};
use serde_json::Value;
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

/// The connection to one `CODEX_HOME`'s daemon, shared by every provider
/// for that home. It opens on first use and is opened again after it
/// closes. Quip never starts, stops or reconfigures the daemon.
pub struct CodexPipe {
    codex_home: PathBuf,
    state_dir: PathBuf,
    /// `None`: `codex_home`'s control socket is verified at each connect.
    socket: Option<TrustedSocket>,
    options: ConnectOptions,
    connection: tokio::sync::Mutex<Option<Arc<Connection>>>,
}

impl fmt::Debug for CodexPipe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CodexPipe")
            .field("codex_home", &self.codex_home)
            .finish_non_exhaustive()
    }
}

impl CodexPipe {
    /// The pipe to `codex_home`'s daemon. `state_dir` is Quip's
    /// `$QUIP_STATE/codex-pipe`, which holds the threads' neutral working
    /// directory; `client_version` is Quip's version, for `initialize`.
    pub fn new(
        codex_home: impl Into<PathBuf>,
        state_dir: impl Into<PathBuf>,
        client_version: &str,
    ) -> Self {
        Self {
            codex_home: codex_home.into(),
            state_dir: state_dir.into(),
            socket: None,
            options: ConnectOptions::new(client_version),
            connection: tokio::sync::Mutex::new(None),
        }
    }

    /// The pipe through a socket already verified for `codex_home`, such as
    /// one a test lays out under a stand-in for `/tmp`.
    pub fn with_socket(
        codex_home: impl Into<PathBuf>,
        state_dir: impl Into<PathBuf>,
        socket: TrustedSocket,
        client_version: &str,
    ) -> Self {
        Self {
            socket: Some(socket),
            ..Self::new(codex_home, state_dir, client_version)
        }
    }

    pub fn codex_home(&self) -> &Path {
        &self.codex_home
    }

    /// The working directory every pipe thread gets: an empty owner-only
    /// directory under Quip's state, never the chat's (CP §4.2).
    pub fn neutral_dir(&self) -> PathBuf {
        self.state_dir.join("neutral")
    }

    /// The open connection, or a new one.
    async fn connection(&self) -> std::result::Result<Arc<Connection>, PipeError> {
        let mut slot = self.connection.lock().await;
        if let Some(connection) = slot.as_ref()
            && connection.closed().is_none()
        {
            return Ok(Arc::clone(connection));
        }
        *slot = None;
        let connection = match &self.socket {
            Some(socket) => {
                Connection::connect_to(socket, &self.codex_home, self.options.clone()).await?
            }
            None => Connection::connect(&self.codex_home, self.options.clone()).await?,
        };
        let connection = Arc::new(connection);
        *slot = Some(Arc::clone(&connection));
        Ok(connection)
    }
}

/// The per-route choices a pipe provider is built with.
#[derive(Clone, Debug)]
pub struct CodexPipeSettings {
    /// The model's slug.
    pub model: String,
    /// The Codex provider id EP resolved; Codex checks it against its own
    /// configuration.
    pub provider_id: String,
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
}

impl CodexPipeSettings {
    /// Settings for `model` on `provider_id` with the pure catalog `catalog`,
    /// with no effort, summary or verbosity set, the service tier cleared and
    /// images on.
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
        }
    }
}

/// Runs model steps through the user's Codex daemon. Clones share the
/// connection.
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

impl CodexPipeProvider {
    pub fn new(pipe: Arc<CodexPipe>, settings: CodexPipeSettings) -> Self {
        let endpoint = EndpointKey::codex_pipe(&pipe.codex_home, &settings.provider_id);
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

    /// How the model's images are charged: as on the direct path, since
    /// Codex sends them to the same API.
    pub fn image_tokens(&self) -> ImageTokenProfile {
        ImageTokenProfile::OpenAiResponses
    }

    fn plan(&self) -> RequestPlan<'_> {
        let settings = &self.settings;
        RequestPlan {
            model: &settings.model,
            endpoint: &self.endpoint,
            effort: settings.effort.as_deref(),
            summary: settings.summary.as_deref(),
            verbosity: settings.verbosity.as_deref(),
            prompt_cache_key: None,
            strip_seals: false,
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

    fn thread_start(&self, projected: Projected, cwd: PathBuf) -> ThreadStart {
        let settings = &self.settings;
        ThreadStart {
            model: settings.model.clone(),
            model_provider: settings.provider_id.clone(),
            cwd,
            base_instructions: projected.base_instructions,
            service_tier: settings.service_tier.clone(),
            tools: projected.tools,
            config: ThreadConfig {
                model_catalog: Some(settings.catalog.path().to_owned()),
                reasoning_effort: settings.effort.clone(),
                reasoning_summary: settings.summary.clone(),
                verbosity: settings.verbosity.clone(),
                disabled_mcp_servers: settings.disabled_mcp_servers.clone(),
                custom_provider: (!settings.built_in).then(|| settings.provider_id.clone()),
            },
        }
    }

    /// Runs one step (CP §4.5): `thread/start` with Quip's prompt and tools
    /// and the overrides, the checks on its answer, the history injected in
    /// frames of at most 8 MiB, the wait, at most [`ECHO_WAIT`], for the echo
    /// of the last injected item, then `turn/start` with empty input. The
    /// returned stream holds the thread; ending or dropping it releases the
    /// thread. A model the pure catalog doesn't list, an item over 12 MiB,
    /// or a request over the API's input item cap fails before anything
    /// reaches the daemon.
    ///
    /// Dropping this future releases whatever it started: a thread whose
    /// start is answered later, and a turn whose start is.
    pub async fn stream(&self, request: CompletionRequest) -> Result<CodexPipeStream> {
        if !self.settings.catalog.lists(&self.settings.model) {
            return Err(unlisted(&self.settings.model));
        }
        let mut projected = self.project(&request)?;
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

        let connection = self.pipe.connection().await.map_err(pipe_error)?;
        let (chunk_bytes, cap) = project::limits_for(connection.max_outbound_frame());
        let chunks = project::chunk(items, &sizes, chunk_bytes, cap)?;
        let expected = Expected {
            model: &self.settings.model,
            provider: &self.settings.provider_id,
            effort: self.settings.effort.as_deref(),
            service_tier: &self.settings.service_tier,
            cwd: &cwd,
            codex_home: &self.pipe.codex_home,
        };
        let params = self.thread_start(projected, cwd.clone());
        let (started, mut route) = connection.thread_start(params).await.map_err(pipe_error)?;
        // On every failure below, dropping `route` releases the thread.
        if let Err(what) = check_started(&started, &expected) {
            return Err(stream::purity(what));
        }
        let thread_id = started.thread_id.clone();
        let injected = chunks.iter().map(Vec::len).sum();
        let last = chunks.last().and_then(|chunk| chunk.last()).map(echo_key);
        for chunk in chunks {
            connection
                .inject_items(&thread_id, chunk)
                .await
                .map_err(pipe_error)?;
        }
        let (queued, echoes) = preflight(&mut route, injected, last).await?;
        let turn_id = connection
            .turn_start(&thread_id)
            .await
            .map_err(pipe_error)?;
        let mapper = EventMapper::new(
            &self.settings.model,
            self.endpoint.clone(),
            self.settings.limits.clone(),
        );
        Ok(CodexPipeStream::new(
            connection,
            route,
            turn_id,
            mapper,
            self.settings.limits.clone(),
            queued,
            echoes,
            declared,
        ))
    }
}

/// What identifies the echo of a history item: its type, role, call id and
/// text, none of which Codex's normalizations change (CP §6.2: ids are
/// added, reasoning gains null fields, images are refitted).
#[derive(Debug, PartialEq, Eq)]
struct EchoKey {
    kind: Option<String>,
    role: Option<String>,
    call_id: Option<String>,
    text: String,
}

fn echo_key(item: &Value) -> EchoKey {
    let field = |name: &str| item.get(name).and_then(Value::as_str).map(str::to_owned);
    let text = match item.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    };
    EchoKey {
        kind: field("type"),
        role: field("role"),
        call_id: field("call_id"),
        text,
    }
}

/// What the thread reports between the last inject answer and
/// `turn/start` (CP §4.5 step 3, §12.1). Codex echoes the thread's scaffold
/// and then each injected item, in order, with turn ids starting
/// [`super::ECHO_TURN_PREFIX`]; the scaffold's size depends on the model, so the step
/// waits, at most [`ECHO_WAIT`], for an echo of the last injected item
/// (`last`, by [`echo_key`]) once at least `injected` echoes have arrived.
/// An MCP server that reports starting for the thread meanwhile would put
/// its tools in the request, so it fails the step as impure, as does a wait
/// that runs out (CP §12.4). Returns the other events, for the stream, and
/// the echo count. Comparing the echoes with what was injected is milestone
/// C2's audit.
///
/// A server whose status arrives only after `turn/start` still costs the
/// request: the stream fails the step as impure once it sees the status.
async fn preflight(
    route: &mut ThreadEvents,
    injected: usize,
    last: Option<EchoKey>,
) -> Result<(VecDeque<ThreadEvent>, usize)> {
    let mut queued = VecDeque::new();
    let mut echoes = 0;
    let deadline = tokio::time::Instant::now() + ECHO_WAIT;
    let mut waiting = last.is_some();
    loop {
        let event = if waiting {
            match tokio::time::timeout_at(deadline, route.recv()).await {
                Ok(Some(event)) => event,
                Ok(None) => return Err(stream::closed(false)),
                Err(_) => {
                    return Err(stream::purity("no pre-flight echo of the injected history"));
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
            ThreadEvent::Notification(ThreadNotification::McpServerStartup { .. }) => {
                return Err(stream::purity("an MCP server starting for the thread"));
            }
            ThreadEvent::Notification(ThreadNotification::RawItemCompleted { turn_id, item })
                if is_echo_turn(turn_id) =>
            {
                echoes += 1;
                if waiting && echoes >= injected && last.as_ref() == Some(&echo_key(item)) {
                    waiting = false;
                }
            }
            ThreadEvent::Closed(reason) => {
                return Err(stream::connection_lost(*reason, false));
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

    /// The echo of an injected item matches it whatever ids or null
    /// reasoning fields Codex added, and a scaffold item never matches a
    /// history item it merely resembles.
    #[test]
    fn echo_keys_ignore_codex_normalizations() {
        use serde_json::json;
        let user = json!({"type": "message", "role": "user",
                          "content": [{"type": "input_text", "text": "hi"},
                                      {"type": "input_image", "image_url": "data:image/png;base64,AA", "detail": "high"}]});
        let echo = json!({"type": "message", "id": "msg_x", "role": "user",
                          "content": [{"type": "input_text", "text": "hi"},
                                      {"type": "input_image", "image_url": "data:image/png;base64,BB"}]});
        assert_eq!(echo_key(&user), echo_key(&echo));
        let agents = json!({"type": "message", "role": "user",
                            "content": [{"type": "input_text", "text": "# AGENTS.md instructions"}]});
        assert_ne!(echo_key(&user), echo_key(&agents));
        let output = json!({"type": "function_call_output", "call_id": "call_1", "output": "ok"});
        let other = json!({"type": "function_call_output", "call_id": "call_2", "output": "ok",
                           "id": "fco_x"});
        assert_ne!(echo_key(&output), echo_key(&other));
        let reasoning = json!({"type": "reasoning", "summary": []});
        let normalized = json!({"type": "reasoning", "summary": [], "content": null,
                                "encrypted_content": null, "id": "rs_x"});
        assert_eq!(echo_key(&reasoning), echo_key(&normalized));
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
