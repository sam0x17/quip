//! The daemon's project trust: the views and choices clients ask for, the
//! baseline a new chat records, and the scans and checks that decide which
//! project resources a chat's turns may start.
//!
//! The service's resource workers hash executables and take the store lock.
//! Only the journal can publish a prepared first-turn grant with its chat.
//! Neither blocks a connection's or the supervisor's task. A check before
//! a spawn or a dispatch only re-evaluates a chat's last scan against the
//! saved decisions as they are now, which costs a status read of the store
//! and of the settings file.

use super::{
    BaselineChat, ChatPresence, ChoiceChat, ChoiceOutcome, Decider, Evaluation, Eviction, Grant,
    IdentityCache, ProjectScan, ScanError, ScanInput, TrustError, TrustStore, apply_choice,
    baseline_diagnostic, baseline_new_chat, child_directory, discovery_root, evaluate,
    evaluate_child, folder_decision,
    scan::{ScanMode, scan_selected},
};
use crate::{
    EnvironmentStore, RuntimePaths, SettingsError, SettingsStore,
    ephemeral::EphemeralChat,
    execution::{protocol, store_error},
    journal::JournalHandle,
    preparation,
};
use quip_store::{Store, StoreError};
use quip_tools::native::{
    CONFIG_DIR_VARIABLE, Cancellation, SESSION_ID_VARIABLE, STATE_DIR_VARIABLE,
};
use quip_types::{
    ClientAction, Command, CommandResult, DefaultProjectTrust, ErrorCode, FolderDecision,
    LaunchExtensions, ProjectTrustUpdate, ProtocolError, ServerResult, Session, SessionId,
};
use std::{
    collections::{HashMap, VecDeque},
    ffi::OsString,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};
use tokio::sync::{Semaphore, oneshot, watch};

mod first_turn;
pub(crate) use first_turn::FirstTurnAdmission;

/// How long an evaluation of a new chat waits for its baseline.
const BASELINE_WAIT: Duration = Duration::from_secs(10);
/// Most failed baselines whose diagnostic the service keeps for views.
const MAX_BASELINE_FAILURES: usize = 128;
/// Most runs of a new chat a baseline looks through for a tool call.
const MAX_BASELINE_RUNS: u32 = 16;
/// Scans and store writes that may run at once.
const WORKERS: usize = 4;

/// An ephemeral chat's grant, which lives in memory with the chat and is
/// never written to the store.
pub(crate) type GrantCell = Arc<Mutex<Option<Grant>>>;

/// What a chat's project trust is evaluated with.
#[derive(Clone)]
pub(crate) struct TrustContext {
    pub(crate) extensions: LaunchExtensions,
    pub(crate) session_id: SessionId,
    /// The directory the chat runs in.
    pub(crate) cwd: PathBuf,
    /// The chat's environment as its tools see it, which resolves bare
    /// commands and `env` templates.
    pub(crate) environment: Vec<(OsString, OsString)>,
    /// An ephemeral chat's grant; a persistent chat's is in the store.
    pub(crate) ephemeral: Option<GrantCell>,
}

/// A read-only scan for the MCP manager. The supervisor checks the binding
/// again and re-evaluates saved decisions before acting on any global server.
pub(crate) struct McpReview {
    pub(crate) context: TrustContext,
    pub(crate) scan: ProjectScan,
    pub(crate) environment_revision: u64,
}

/// How a turn's scan of its chat's folder went.
pub(crate) enum TurnScan {
    Scanned(Arc<ProjectScan>),
    /// The folder could not be scanned, so none of its resources start.
    Failed,
    /// The request was cancelled first, which says nothing about the folder.
    Cancelled,
}

/// The daemon's project trust, shared by its connections and its turns.
pub(crate) struct ProjectTrust {
    store: TrustStore,
    identities: IdentityCache,
    /// The canonical state and configuration directories.
    paths: RuntimePaths,
    settings: Option<SettingsStore>,
    /// The `default_project_trust` last read, which stays in force while the
    /// settings file cannot be read.
    policy: Mutex<Option<DefaultProjectTrust>>,
    workers: Arc<Semaphore>,
    // A timed-out filesystem read holds its permit until the worker exits.
    // Repeated manager polls must leave turn and trust workers available.
    mcp_reviews: Arc<Semaphore>,
    /// Orphaned grants which could not be removed on disk. Never lend
    /// one to a competing creation with the same ID.
    orphaned: Mutex<HashMap<SessionId, u64>>,
    /// Baselines still running, by chat.
    baselines: Mutex<HashMap<SessionId, watch::Receiver<bool>>>,
    /// How long an evaluation waits for its chat's baseline.
    baseline_wait: Duration,
    /// The diagnostic of each chat whose baseline failed, oldest first.
    failures: Mutex<VecDeque<(SessionId, String)>>,
}

impl ProjectTrust {
    pub(crate) fn new(paths: &RuntimePaths) -> Self {
        // `new` resolves the existing directories to canonical paths, which
        // a chat's tools see as `QUIP_HOME` and `QUIP_CONFIG_HOME`.
        let paths =
            RuntimePaths::new(&paths.state, &paths.config).unwrap_or_else(|_| paths.clone());
        Self {
            store: TrustStore::new(&paths.state),
            identities: IdentityCache::new(),
            settings: SettingsStore::open(&paths.config).ok(),
            paths,
            policy: Mutex::new(None),
            workers: Arc::new(Semaphore::new(WORKERS)),
            mcp_reviews: Arc::new(Semaphore::new(2)),
            orphaned: Mutex::default(),
            baselines: Mutex::default(),
            baseline_wait: BASELINE_WAIT,
            failures: Mutex::default(),
        }
    }

    /// `default_project_trust` now. While the settings file cannot be read,
    /// the value last read applies, and before any read `ask`.
    pub(crate) fn policy(&self) -> DefaultProjectTrust {
        let read = self.read_policy();
        let mut last = lock(&self.policy);
        match read {
            Some(policy) => {
                *last = Some(policy);
                policy
            }
            None => last.unwrap_or_default(),
        }
    }

    /// `default_project_trust` as the settings file sets it now, `ask`
    /// when there is no file, or `None` when it or its directory cannot be
    /// read.
    fn read_policy(&self) -> Option<DefaultProjectTrust> {
        match self.settings.as_ref()?.load_cached() {
            Ok(snapshot) => Some(snapshot.settings.default_project_trust),
            // No file means the defaults.
            Err(SettingsError::Missing) => Some(DefaultProjectTrust::Ask),
            Err(_) => None,
        }
    }

    /// What a store write may evict under the policy in force now, read
    /// before the write takes the store lock: no untrusted grant while it
    /// is `always`, which would admit the pending resources of the grant's
    /// chat. While the settings file cannot be read, evaluations follow the
    /// value last read, but a write keeps every grant, as `quip trust`
    /// does: the file may set `always` once it can be read again.
    fn eviction(&self) -> Eviction {
        match self.read_policy() {
            Some(policy) => {
                *lock(&self.policy) = Some(policy);
                Eviction::under(policy)
            }
            None => Eviction::KeepGrants,
        }
    }

    /// The chat's grant: an ephemeral chat's from memory, a persistent
    /// chat's from the store.
    fn grant(&self, context: &TrustContext, snapshot: &super::Snapshot) -> Option<Grant> {
        match &context.ephemeral {
            Some(cell) => lock(cell).clone(),
            None => self.saved_grant(context.session_id, snapshot),
        }
    }

    /// Scans the chat's folder, hashing only files the identity cache does
    /// not hold. It blocks.
    fn scan(&self, context: &TrustContext) -> Result<ProjectScan, ScanError> {
        self.scan_for(context, ScanMode::Review)
    }

    fn scan_for(&self, context: &TrustContext, mode: ScanMode) -> Result<ProjectScan, ScanError> {
        scan_selected(
            &ScanInput {
                cwd: &context.cwd,
                environment: &context.environment,
                config_dir: &self.paths.config,
            },
            &self.identities,
            &context.extensions,
            mode,
        )
    }

    /// The root chat's `scan` against the saved decisions, its grant and the
    /// policy as they are now. It reads the store only when its file
    /// changed, and never hashes.
    pub(crate) fn evaluate_scan(&self, context: &TrustContext, scan: &ProjectScan) -> Evaluation {
        let snapshot = self.store.snapshot();
        let grant = self.grant(context, &snapshot);
        evaluate(scan, grant.as_ref(), &snapshot, self.policy())
    }

    /// Whether the resource `id` with `entry_digest`, from the root chat's
    /// `scan`, starts now: the check before each spawn and dispatch.
    pub(crate) fn admits(
        &self,
        context: &TrustContext,
        scan: &ProjectScan,
        id: &str,
        entry_digest: &str,
    ) -> bool {
        self.evaluate_scan(context, scan).admits(id, entry_digest)
    }

    /// The context a root chat's turn evaluates with, for the chat's
    /// directory `cwd` and captured `environment`, which gains the variables
    /// the chat's tools see. `ephemeral` is an ephemeral chat's grant.
    pub(crate) fn context(
        &self,
        session_id: SessionId,
        cwd: &Path,
        environment: Vec<(OsString, OsString)>,
        ephemeral: Option<GrantCell>,
    ) -> TrustContext {
        TrustContext {
            extensions: Default::default(),
            session_id,
            cwd: cwd.to_path_buf(),
            environment: tool_environment(environment, session_id, &self.paths),
            ephemeral,
        }
    }

    /// The decision that governs the folder of the chat `session` now: the
    /// chat's grant, the saved decisions and `default_project_trust`, as an
    /// evaluation resolves them, without a scan. A child agent's chat
    /// follows its root chat's folder and grant, read from `journal`, as its
    /// resources do. `ephemeral` is an ephemeral chat's grant. `None` when
    /// the folder cannot be opened or the root chat cannot be read, which
    /// trusts nothing. Skills read it to put a trusted folder's own first.
    /// It blocks.
    pub(crate) fn folder_decision(
        &self,
        journal: &JournalHandle,
        session: &Session,
        ephemeral: Option<&GrantCell>,
    ) -> Option<FolderDecision> {
        let (id, cwd, ephemeral) = if session.root_id == session.id {
            (
                session.id,
                PathBuf::from(session.effective_cwd()),
                ephemeral,
            )
        } else {
            let root_id = session.root_id;
            let root = call_blocking(journal, move |store| store.get_session(root_id))?;
            (root.id, PathBuf::from(root.effective_cwd()), None)
        };
        let root = discovery_root(&cwd).ok()?;
        let snapshot = self.store.snapshot();
        let grant = match ephemeral {
            Some(cell) => lock(cell).clone(),
            None => self.saved_grant(id, &snapshot),
        };
        Some(folder_decision(
            root.to_str()?,
            grant.as_ref(),
            &snapshot,
            self.policy(),
        ))
    }

    /// Scans a root chat's folder and evaluates it now, for a caller that
    /// already runs on a blocking worker and has waited for the chat's
    /// baseline. `None` when the folder cannot be scanned, which admits
    /// nothing. It blocks.
    pub(crate) fn evaluate_now(&self, context: &TrustContext) -> Option<(ProjectScan, Evaluation)> {
        let scan = self.scan(context).ok()?;
        let evaluation = self.evaluate_scan(context, &scan);
        Some((scan, evaluation))
    }

    /// Scans a root chat's folder for a model request, after the chat's
    /// baseline, if one still runs.
    pub(crate) async fn scan_for_turn(
        self: &Arc<Self>,
        context: &TrustContext,
        cancellation: &Cancellation,
    ) -> TurnScan {
        self.settle_baseline(context.session_id, cancellation).await;
        let trust = self.clone();
        let context = context.clone();
        match preparation::readonly(self.workers.clone(), cancellation, move |_| {
            Ok(trust.scan(&context))
        })
        .await
        {
            Ok(Some(Ok(scan))) => TurnScan::Scanned(Arc::new(scan)),
            Ok(Some(Err(_))) | Err(_) => TurnScan::Failed,
            Ok(None) => TurnScan::Cancelled,
        }
    }

    /// Scan before the request enters the supervisor queue. Even a cold
    /// executable hash therefore cannot hold up cancellation or another
    /// chat. A timeout leaves global connects off until a successful review.
    pub(crate) async fn review_mcp(
        self: &Arc<Self>,
        journal: &JournalHandle,
        bound: Option<&Arc<EphemeralChat>>,
        session_id: SessionId,
        extensions: LaunchExtensions,
    ) -> Option<Box<McpReview>> {
        let review = async {
            let chat = ChatSource::find(journal, bound, session_id).await.ok()?;
            if chat.session.archived || chat.session.parent_id.is_some() {
                return None;
            }
            self.settle_baseline(session_id, &Cancellation::new()).await;
            let trust = self.clone();
            preparation::readonly(self.mcp_reviews.clone(), &Cancellation::new(), move |_| {
                let Ok(mut context) = chat.context(&trust.paths) else {
                    return Ok(None);
                };
                context.extensions = extensions;
                let Ok(scan) = trust.scan_for(&context, ScanMode::McpView) else {
                    return Ok(None);
                };
                Ok(Some(Box::new(McpReview {
                    context,
                    scan,
                    environment_revision: chat.session.environment_revision(),
                })))
            })
            .await
            .ok()??
        };
        tokio::time::timeout(Duration::from_secs(3), review)
            .await
            .ok()
            .flatten()
    }

    /// The chat's view, which writes nothing. A child chat's view follows
    /// its root chat's decision.
    pub(crate) async fn view(
        self: &Arc<Self>,
        journal: &JournalHandle,
        bound: Option<&Arc<EphemeralChat>>,
        session_id: SessionId,
        extensions: LaunchExtensions,
    ) -> Result<ServerResult, ProtocolError> {
        let chat = ChatSource::find(journal, bound, session_id).await?;
        let root = if chat.session.root_id == chat.session.id {
            None
        } else {
            Some(ChatSource::find(journal, bound, chat.session.root_id).await?)
        };
        self.settle_baseline(session_id, &Cancellation::new()).await;
        let trust = self.clone();
        let evaluation = self
            .run(move || match root {
                None => {
                    let mut context = chat.context(&trust.paths)?;
                    context.extensions = extensions;
                    let scan = trust.scan(&context).map_err(scan_error)?;
                    Ok(trust.evaluate_scan(&context, &scan))
                }
                Some(root) => trust.evaluate_child(&root, &chat),
            })
            .await?;
        Ok(self.answer(session_id, evaluation))
    }

    /// Applies a user's choice for the chat and returns its view afterwards.
    pub(crate) async fn choose(
        self: &Arc<Self>,
        durable: &JournalHandle,
        journal: &JournalHandle,
        bound: Option<&Arc<EphemeralChat>>,
        extensions: LaunchExtensions,
        update: ProjectTrustUpdate,
    ) -> Result<ServerResult, ProtocolError> {
        let session_id = update.session_id;
        let chat = ChatSource::find(journal, bound, session_id).await?;
        if chat.session.root_id != chat.session.id {
            return Err(TrustError::Child.into());
        }
        self.settle_baseline(session_id, &Cancellation::new()).await;
        let trust = self.clone();
        let durable = durable.clone();
        let evaluation = self
            .run(move || {
                let mut context = chat.context(&trust.paths)?;
                context.extensions = extensions;
                let scan = trust.scan(&context).map_err(scan_error)?;
                let presence = trust.presence(&durable);
                let outcome = apply_choice(
                    &trust.store,
                    &ChoiceChat {
                        session_id,
                        root_id: chat.session.root_id,
                        ephemeral: context.ephemeral.is_some(),
                        scan: &scan,
                    },
                    &update,
                    Decider::Tui,
                    &presence,
                    trust.eviction(),
                )?;
                if let Some(cell) = &context.ephemeral {
                    // A choice saved for the folder replaces the chat's own
                    // grant, as it does a persistent chat's.
                    *lock(cell) = match outcome {
                        ChoiceOutcome::EphemeralGrant(grant) => Some(grant),
                        ChoiceOutcome::Saved { .. } => None,
                    };
                }
                Ok(trust.evaluate_scan(&context, &scan))
            })
            .await?;
        Ok(self.answer(session_id, evaluation))
    }

    /// Starts the baseline of the persistent chat that `result`, the answer
    /// to a request [`creates_chat`] matched, created, before the daemon
    /// sends the answer.
    pub(crate) fn begin_created(
        self: &Arc<Self>,
        result: &Result<ServerResult, ProtocolError>,
        durable: &JournalHandle,
        extensions: LaunchExtensions,
    ) {
        if let Ok(result) = result
            && let Some(session) = created_session(result)
        {
            self.begin_baseline(
                session.clone(),
                durable.clone(),
                durable.clone(),
                None,
                extensions,
            );
        }
    }

    /// Starts the baseline of the ephemeral chat that `receipt` opened,
    /// before the daemon sends the receipt.
    pub(crate) fn begin_opened(
        self: &Arc<Self>,
        chat: &Arc<EphemeralChat>,
        receipt: &ServerResult,
        durable: &JournalHandle,
        extensions: LaunchExtensions,
    ) {
        if let Some(session) = created_session(receipt) {
            self.begin_baseline(
                session.clone(),
                chat.journal.clone(),
                durable.clone(),
                Some(chat),
                extensions,
            );
        }
    }

    /// Records a new root chat's folder resources as approved when an
    /// explicitly trusted parent folder governs it, in a task of its own, so
    /// the creation's reply never waits for it. An evaluation of the chat
    /// waits for it first, for up to 10 seconds. A failure leaves the
    /// resources pending and adds a diagnostic to the chat's view. `journal`
    /// holds the chat, and `durable` the chats whose grants the store keeps.
    fn begin_baseline(
        self: &Arc<Self>,
        session: Session,
        journal: JournalHandle,
        durable: JournalHandle,
        bound: Option<&Arc<EphemeralChat>>,
        extensions: LaunchExtensions,
    ) {
        if session.parent_id.is_some() || session.root_id != session.id {
            return;
        }
        let id = session.id;
        let (done, wait) = watch::channel(false);
        lock(&self.baselines).insert(id, wait.clone());
        let chat = ChatSource::new(session, bound);
        let trust = self.clone();
        tokio::spawn(async move {
            let result = trust.baseline(chat, journal, durable, extensions).await;
            {
                let mut baselines = lock(&trust.baselines);
                if baselines
                    .get(&id)
                    .is_some_and(|own| own.same_channel(&wait))
                {
                    baselines.remove(&id);
                }
            }
            let mut failures = lock(&trust.failures);
            failures.retain(|(chat, _)| *chat != id);
            if let Err(diagnostic) = result {
                if failures.len() >= MAX_BASELINE_FAILURES {
                    failures.pop_front();
                }
                failures.push_back((id, diagnostic));
            }
            drop(failures);
            let _ = done.send(true);
        });
    }

    async fn baseline(
        self: &Arc<Self>,
        chat: ChatSource,
        journal: JournalHandle,
        durable: JournalHandle,
        extensions: LaunchExtensions,
    ) -> Result<(), String> {
        let trust = self.clone();
        let result = preparation::readonly(self.workers.clone(), &Cancellation::new(), move |_| {
            Ok(trust.record_baseline(&chat, &journal, &durable, extensions))
        })
        .await;
        match result {
            Ok(Some(result)) => result,
            Ok(None) => Ok(()),
            Err(reason) => Err(baseline_diagnostic(&reason)),
        }
    }

    /// The baseline itself. It blocks.
    fn record_baseline(
        &self,
        chat: &ChatSource,
        journal: &JournalHandle,
        durable: &JournalHandle,
        extensions: LaunchExtensions,
    ) -> Result<(), String> {
        let mut context = chat
            .context(&self.paths)
            .map_err(|error| baseline_diagnostic(&error.message))?;
        context.extensions = extensions;
        let scan = self
            .scan_for(&context, ScanMode::Baseline)
            .map_err(|error| baseline_diagnostic(&error))?;
        let grant = context
            .ephemeral
            .as_ref()
            .and_then(|cell| lock(cell).clone());
        let id = chat.session.id;
        // The journal records a tool call before it starts, so a tool that
        // could have written the folder before the scan is found here. A
        // chat that cannot be looked up counts as having acted, so nothing
        // is written.
        let has_acted =
            || call_blocking(journal, move |store| agent_acted(store, id)).unwrap_or(true);
        let presence = self.presence(durable);
        baseline_new_chat(
            &self.store,
            &BaselineChat {
                session_id: id,
                root_id: chat.session.root_id,
                scan: &scan,
                ephemeral_grant: grant.as_ref(),
            },
            &has_acted,
            &presence,
            self.eviction(),
        )
        .map(drop)
        .map_err(|error| baseline_diagnostic(&error))
    }

    /// Waits for the chat's baseline, if one still runs, for up to 10
    /// seconds.
    pub(crate) async fn settle_baseline(&self, session_id: SessionId, cancellation: &Cancellation) {
        let Some(mut wait) = lock(&self.baselines).get(&session_id).cloned() else {
            return;
        };
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => {}
            _ = tokio::time::timeout(self.baseline_wait, wait.wait_for(|done| *done)) => {}
        }
    }

    /// Removes the grants of chats the journal no longer has, or whose
    /// folder changed, when the daemon starts. A failure leaves them for the
    /// next write.
    pub(crate) async fn collect_garbage(self: &Arc<Self>, durable: &JournalHandle) {
        let trust = self.clone();
        let durable = durable.clone();
        let result = tokio::task::spawn_blocking(move || {
            let presence = trust.presence(&durable);
            let result = trust.store.collect_garbage(&presence);
            if result.is_err() {
                for (id, grant) in &trust.store.snapshot().file.sessions {
                    if presence(*id) == ChatPresence::Missing {
                        lock(&trust.orphaned).insert(*id, grant.revision);
                    }
                }
            }
            result
        })
        .await;
        if let Ok(Err(error)) = result {
            eprintln!("quip: could not remove stale project trust grants: {error}");
        }
    }

    /// What the journal knows about each chat with a grant in the store,
    /// read in one job. It blocks. A chat it cannot look up is `Unknown`, so
    /// its grant stays.
    fn presence(&self, durable: &JournalHandle) -> impl Fn(SessionId) -> ChatPresence + use<> {
        let ids: Vec<SessionId> = self
            .store
            .snapshot()
            .file
            .sessions
            .keys()
            .copied()
            .collect();
        let found = if ids.is_empty() {
            Vec::new()
        } else {
            call_blocking(durable, move |store| {
                Ok(ids
                    .into_iter()
                    .map(|id| (id, lookup(store, id)))
                    .collect::<Vec<_>>())
            })
            .unwrap_or_default()
        };
        let found: HashMap<SessionId, ChatPresence> = found
            .into_iter()
            .map(|(id, lookup)| {
                let presence = match lookup {
                    Lookup::Present { archived, cwd } => ChatPresence::Present {
                        archived,
                        root: discovery_root(Path::new(&cwd))
                            .ok()
                            .and_then(|root| root.to_str().map(str::to_owned)),
                    },
                    Lookup::Missing => ChatPresence::Missing,
                    Lookup::Unknown => ChatPresence::Unknown,
                };
                (id, presence)
            })
            .collect();
        move |id| found.get(&id).cloned().unwrap_or(ChatPresence::Unknown)
    }

    /// A child chat's evaluation: the resources its root chat admits now,
    /// by id and digest, in the child's own folder. It blocks.
    fn evaluate_child(
        &self,
        root: &ChatSource,
        child: &ChatSource,
    ) -> Result<Evaluation, ProtocolError> {
        let root_context = root.context(&self.paths)?;
        let root_scan = self.scan(&root_context).map_err(scan_error)?;
        let root_evaluation = self.evaluate_scan(&root_context, &root_scan);
        let mut context = child.context(&self.paths)?;
        context.cwd = child_directory(
            Path::new(root.session.effective_cwd()),
            &root_scan,
            &context.cwd,
        );
        let child_scan = self.scan(&context).map_err(scan_error)?;
        Ok(evaluate_child(
            &root_evaluation,
            &root_scan,
            &child_scan,
            root.session.id,
        ))
    }

    /// The view of `evaluation`, with the chat's failed baseline first among
    /// its diagnostics.
    fn answer(&self, session_id: SessionId, mut evaluation: Evaluation) -> ServerResult {
        if let Some((_, failure)) = lock(&self.failures)
            .iter()
            .find(|(chat, _)| *chat == session_id)
        {
            evaluation.diagnostics.insert(0, failure.clone());
        }
        ServerResult::ProjectTrust(Box::new(evaluation.view(session_id)))
    }

    /// Runs `operation` on one of the service's workers.
    async fn run<T: Send + 'static>(
        &self,
        operation: impl FnOnce() -> Result<T, ProtocolError> + Send + 'static,
    ) -> Result<T, ProtocolError> {
        preparation::readonly(self.workers.clone(), &Cancellation::new(), move |_| {
            Ok(operation())
        })
        .await
        .map_err(|reason| protocol(ErrorCode::Internal, reason))?
        .ok_or_else(|| protocol(ErrorCode::Busy, "project trust lookup cancelled"))?
    }
}

/// Whether `action` creates a persistent chat, whose baseline
/// [`ProjectTrust::begin_created`] starts. A connection bound to an
/// ephemeral chat creates none.
pub(crate) fn creates_chat(action: &ClientAction, bound: bool) -> bool {
    !bound
        && matches!(action, ClientAction::Execute(command)
            if matches!(command.command, Command::CreateSession { .. }))
}

/// The chat a creation's result holds, if the result is one.
fn created_session(result: &ServerResult) -> Option<&Session> {
    match result {
        ServerResult::Command(outcome) => match &outcome.result {
            CommandResult::Session(session) => Some(session),
            _ => None,
        },
        _ => None,
    }
}

/// A chat environment as its tools see it: with the chat's id and the
/// daemon's directories `paths`, canonical, as a turn sets them. A scan with
/// it resolves commands and `env` templates as the chat's turns do, which is
/// how `quip trust` evaluates a folder with a chat's environment.
pub fn tool_environment(
    mut environment: Vec<(OsString, OsString)>,
    session_id: SessionId,
    paths: &RuntimePaths,
) -> Vec<(OsString, OsString)> {
    for (name, value) in [
        (SESSION_ID_VARIABLE, OsString::from(session_id.to_string())),
        (STATE_DIR_VARIABLE, paths.state.clone().into_os_string()),
        (CONFIG_DIR_VARIABLE, paths.config.clone().into_os_string()),
    ] {
        environment.retain(|(key, _)| key.as_os_str() != name);
        environment.push((name.into(), value));
    }
    environment
}

/// A chat as the journal has it, with an ephemeral chat's environment and
/// grant.
struct ChatSource {
    session: Session,
    ephemeral: Option<(Vec<(OsString, OsString)>, GrantCell)>,
}

impl ChatSource {
    fn new(session: Session, bound: Option<&Arc<EphemeralChat>>) -> Self {
        let ephemeral = bound
            .filter(|chat| chat.id == session.id)
            .map(|chat| (chat.environment.clone(), chat.trust_grant.clone()));
        Self { session, ephemeral }
    }

    /// The chat in `journal`: the bound ephemeral chat's own journal, or
    /// the persistent one. An ephemeral chat another connection holds is
    /// not found.
    async fn find(
        journal: &JournalHandle,
        bound: Option<&Arc<EphemeralChat>>,
        session_id: SessionId,
    ) -> Result<Self, ProtocolError> {
        let session = journal
            .call(move |store| store.get_session(session_id))
            .await
            .map_err(store_error)?;
        Ok(Self::new(session, bound))
    }

    /// Loads a persistent chat's environment snapshot. It blocks. A chat
    /// without a snapshot has no environment, so bare commands cannot be
    /// found.
    fn context(&self, paths: &RuntimePaths) -> Result<TrustContext, ProtocolError> {
        let environment = match (&self.ephemeral, self.session.environment) {
            (Some((environment, _)), _) => environment.clone(),
            (None, Some(id)) => EnvironmentStore::open(&paths.state)
                .and_then(|store| store.load(id))
                .map_err(|error| protocol(ErrorCode::InvalidRequest, error.to_string()))?,
            (None, None) => Vec::new(),
        };
        Ok(TrustContext {
            extensions: Default::default(),
            session_id: self.session.id,
            cwd: PathBuf::from(self.session.effective_cwd()),
            environment: tool_environment(environment, self.session.id, paths),
            ephemeral: self.ephemeral.as_ref().map(|(_, cell)| cell.clone()),
        })
    }
}

/// Whether the chat's agent has prepared a tool call in any of its runs. A
/// run alone writes nothing: a chat's first turn may start before its
/// baseline is recorded, and waits for it before the model is asked. A
/// chat with [`MAX_BASELINE_RUNS`] runs or more is no new chat and counts
/// as having acted.
fn agent_acted(store: &Store, id: SessionId) -> quip_store::Result<bool> {
    let mut after = None;
    let mut seen = 0;
    loop {
        let runs = store.list_runs(Some(id), after, MAX_BASELINE_RUNS)?;
        let Some(last) = runs.last() else {
            return Ok(false);
        };
        for run in &runs {
            if !store.list_run_tools(run.id, None, 1)?.is_empty() {
                return Ok(true);
            }
        }
        seen += runs.len();
        if seen >= MAX_BASELINE_RUNS as usize {
            return Ok(true);
        }
        after = Some(last.id);
    }
}

/// What the journal holds for a chat with a grant.
enum Lookup {
    Present { archived: bool, cwd: String },
    Missing,
    Unknown,
}

fn lookup(store: &Store, id: SessionId) -> Lookup {
    match store.get_session(id) {
        Ok(session) => Lookup::Present {
            archived: session.archived,
            cwd: session.effective_cwd().to_owned(),
        },
        Err(StoreError::NotFound { .. }) => Lookup::Missing,
        Err(_) => Lookup::Unknown,
    }
}

/// Runs `action` on the journal's worker from a thread outside the async
/// runtime. `None` when the worker stopped or the action failed.
fn call_blocking<T: Send + 'static>(
    journal: &JournalHandle,
    action: impl FnOnce(&mut Store) -> quip_store::Result<T> + Send + 'static,
) -> Option<T> {
    let (reply, receive) = oneshot::channel();
    journal
        .0
        .blocking_send(Box::new(move |store| {
            let _ = reply.send(action(store));
        }))
        .ok()?;
    receive.blocking_recv().ok()?.ok()
}

/// A folder that cannot be scanned, such as a working directory that no
/// longer exists.
fn scan_error(error: ScanError) -> ProtocolError {
    protocol(ErrorCode::InvalidRequest, error.to_string())
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests;
