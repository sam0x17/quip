//! Apply an approved binary to the user service and its PATH entry.

pub(crate) mod activity;
pub(crate) mod automatic;
pub(crate) mod manual;
pub(crate) mod progress;
pub(crate) mod timing;
use activity::Phase;

use crate::{capacity_view::CapacityView, release_update, source_update};
use clap::Args;
use quip_runtime::{
    RuntimePaths,
    service::{ServiceError, ServiceManager, ServiceSpec, ServiceStatus, SystemCommandRunner},
    update_queue::{
        QueuedUpdate, SOURCE_CHECK_INTERVAL, SourceUpdateCheck, UpdateQueue, UpdateQueueError,
    },
};
use std::{
    fs::{self, File, Metadata},
    io::{self, Read},
    os::unix::fs::{MetadataExt, symlink},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Args)]
#[command(group(clap::ArgGroup::new("drain_action").args(["review_drained", "install_drained", "activate_drained", "cancel_drained"])))]
#[command(group(clap::ArgGroup::new("recovery_action").args(["review_recovery", "recover_drained"])))]
pub(crate) struct UpdateArgs {
    /// Stage this locally built, verified executable.
    #[arg(long, requires = "sha256")]
    from_binary: Option<PathBuf>,
    /// Required SHA-256 of the candidate binary.
    #[arg(long, requires = "from_binary")]
    sha256: Option<String>,
    /// Override the installed quip command found on PATH.
    #[arg(long)]
    install_path: Option<PathBuf>,
    /// Inspect the running predecessor and print its drained update proof.
    #[arg(long, value_name="APPROVAL_ID", requires_all=["install_path","from_binary"], conflicts_with_all=["wait","automatic","drain_proof","drain_change"])]
    review_drained: Option<quip_types::CommandId>,
    /// Remove this exact managed llama.cpp context pin during the approved drain.
    #[arg(long, requires_all=["drain_action","expected_revision","expected_digest"], value_parser=clap::value_parser!(u32).range(1..))]
    unpin_context: Option<u32>,
    /// Original settings revision, also on retries after the unpin.
    #[arg(long, requires = "unpin_context")]
    expected_revision: Option<u64>,
    /// Original settings SHA-256 including comments and formatting.
    #[arg(long, requires = "unpin_context")]
    expected_digest: Option<String>,
    /// Drain the reviewed instance and publish the candidate while inhibited.
    #[arg(
        long,
        value_name = "APPROVAL_ID",
        group = "drain_change",
        requires = "drain_proof"
    )]
    install_drained: Option<quip_types::CommandId>,
    /// Permit the approved generation to start and migrate the journal.
    #[arg(
        long,
        value_name = "APPROVAL_ID",
        group = "drain_change",
        requires = "drain_proof"
    )]
    activate_drained: Option<quip_types::CommandId>,
    /// Retire an untouched drain of a healthy original generation.
    #[arg(
        long,
        value_name = "APPROVAL_ID",
        group = "drain_change",
        requires = "drain_proof"
    )]
    cancel_drained: Option<quip_types::CommandId>,
    /// Review a failed drain or ordinary rollback offline with a fresh approval ID.
    #[arg(long, value_name="NEW_ID", group="drain_change", requires="recovery_kind", conflicts_with_all=["unpin_context","recovery_proof"])]
    review_recovery: Option<quip_types::CommandId>,
    /// Retire a lost ticket or publish an inhibited forward repair offline.
    #[arg(long, visible_alias="publish-recovery", value_name="NEW_ID", group="drain_change", requires_all=["recovery_kind","recovery_proof"], conflicts_with="unpin_context")]
    recover_drained: Option<quip_types::CommandId>,
    /// Abandon an unresolved stop before publication. Leave the original inhibited.
    #[arg(
        long,
        value_name = "PRIOR_ID",
        group = "recovery_kind",
        requires_all = ["recovery_action", "drain_proof"]
    )]
    abandon_drain: Option<quip_types::CommandId>,
    /// Replace a failed starting generation with the verified new executable.
    #[arg(
        long,
        value_name = "PRIOR_ID",
        group = "recovery_kind",
        requires_all = ["recovery_action", "drain_proof"]
    )]
    repair_drain: Option<quip_types::CommandId>,
    /// Repair a stopped ordinary rollback with this queued approval ID.
    #[arg(long, value_name="PRIOR_ID", group="recovery_kind", requires_all=["recovery_action","failed_sha256","install_path","from_binary"], conflicts_with_all=["drain_proof","wait","automatic"])]
    repair_rollback: Option<quip_types::CommandId>,
    /// SHA-256 of the failed ordinary candidate, retained in the service store.
    #[arg(long, requires = "repair_rollback")]
    failed_sha256: Option<String>,
    /// New proof from --review-recovery. Reuse as --drain-proof for activation.
    #[arg(long, requires = "recover_drained")]
    recovery_proof: Option<String>,
    /// Approval proof for the drain being continued or recovered.
    #[arg(long,requires_all=["install_path","from_binary","drain_change"],conflicts_with_all=["wait","automatic"])]
    drain_proof: Option<String>,
    /// Wait for an active turn to finish before applying the update.
    #[arg(long)]
    wait: bool,
    #[arg(long, hide = true, conflicts_with = "from_binary")]
    automatic: bool,
}

impl UpdateArgs {
    fn explicit_target(&self) -> bool {
        self.from_binary.is_some() || self.install_path.is_some()
    }

    fn wait_between_turns(&self) -> bool {
        self.wait && !self.explicit_target()
    }
}

// Neither the terminal nor its SSH control channel owns the worker.
// The installation's locks serialize discovery and activation.
fn worker(paths: &RuntimePaths, executable: &Path) -> tokio::process::Command {
    use std::process::Stdio;
    let mut command = tokio::process::Command::new(executable);
    command
        .arg("--state-dir")
        .arg(&paths.state)
        .arg("--config-dir")
        .arg(&paths.config)
        .args(["update", "--wait"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    command
}

fn local_launcher(paths: &RuntimePaths) -> Result<PathBuf> {
    let home = std::env::var_os("HOME").ok_or("HOME is unset")?;
    install_entry(&default_install_entry(Path::new(&home))?, &paths.config)
}

/// Only a Cargo Git install of the official repository has a source to
/// check, so a crates.io install never starts the periodic check. An install
/// this cannot read is checked, as every install was before.
fn may_follow_main(paths: &RuntimePaths) -> bool {
    local_launcher(paths)
        .and_then(|entry| Ok(source_update::follows_main(&entry)?))
        .unwrap_or(true)
}

fn auto_enabled(paths: &RuntimePaths) -> bool {
    quip_runtime::settings::SettingsStore::open(&paths.config)
        .and_then(|store| store.load())
        .is_ok_and(|snapshot| snapshot.settings.auto_update)
}

/// Whether `quip update` may install a crates.io release. A crates.io install
/// updates through Cargo, and only when asked: the background process
/// never builds one, and a queued update or a queue this cannot read takes
/// precedence. Release detection targets the running executable, so an
/// explicit destination or staged binary must go through the queue.
fn may_install_release(paths: &RuntimePaths, options: &UpdateArgs) -> bool {
    !options.automatic
        && !options.explicit_target()
        && !UpdateQueue::open(paths)
            .ok()
            .flatten()
            .is_some_and(|queue| queue.has_pending().unwrap_or(true))
}

const QUEUED_BUSY: &str = r#"{"state":"queued","reason":"busy"}"#;
const IDLE_POLL: Duration = Duration::from_secs(5);

// Both a user shell and a model tool keep their daemon busy until they
// return. They inherit its two directories, even for a custom profile.
// Compare the resolved paths so flags can still target another daemon.
pub(crate) fn from_own_chat(paths: &RuntimePaths) -> bool {
    use quip_tools::{CONFIG_DIR_VARIABLE, SESSION_ID_VARIABLE, STATE_DIR_VARIABLE};
    let (Ok(id), Some(state), Some(config)) = (
        std::env::var(SESSION_ID_VARIABLE),
        std::env::var_os(STATE_DIR_VARIABLE),
        std::env::var_os(CONFIG_DIR_VARIABLE),
    ) else {
        return false;
    };
    id.parse::<quip_types::SessionId>().is_ok()
        && RuntimePaths::new(state, config)
            .is_ok_and(|chat| chat.state == paths.state && chat.config == paths.config)
}

pub(crate) const SELF_WAIT: &str = "Quip needs this chat's command to finish before it can update. Run `quip update --wait` in a separate terminal.";

pub(crate) fn self_wait() -> Box<dyn std::error::Error> {
    use crate::exit::{CliExit, ExitCode};
    CliExit::new(ExitCode::Blocked, SELF_WAIT).into()
}

pub(crate) async fn run(paths: RuntimePaths, options: UpdateArgs) -> Result<()> {
    use quip_runtime::service::{
        DrainAction, DrainRecovery, DrainRequest, DrainUnpin, RecoveryKind,
    };
    let drain = [
        (options.review_drained, DrainAction::Review),
        (options.install_drained, DrainAction::Install),
        (options.activate_drained, DrainAction::Activate),
        (options.cancel_drained, DrainAction::Cancel),
        (options.review_recovery, DrainAction::Review),
        (options.recover_drained, DrainAction::Install),
    ]
    .into_iter()
    .find_map(|(id, action)| id.map(|id| (id, action)));
    if let Some((id, action)) = drain {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or("HOME is unset")?;
        let path = install_entry(
            options
                .install_path
                .as_deref()
                .ok_or("missing install path")?,
            &paths.config,
        )?;
        let digest = options
            .sha256
            .as_deref()
            .ok_or("missing candidate digest")?;
        let service = manager(
            &paths,
            &home,
            options.from_binary.ok_or("missing candidate executable")?,
        )?;
        let recovery = match (
            options.abandon_drain,
            options.repair_drain,
            options.repair_rollback,
        ) {
            (None, None, None) => None,
            (None, None, Some(prior)) => Some(DrainRecovery {
                kind: RecoveryKind::Rollback,
                prior,
                proof: options
                    .failed_sha256
                    .as_deref()
                    .ok_or("missing failed candidate digest")?,
            }),
            (Some(prior), None, None) | (None, Some(prior), None) => Some(DrainRecovery {
                kind: if options.abandon_drain.is_some() {
                    RecoveryKind::Abandon
                } else {
                    RecoveryKind::Repair
                },
                prior,
                proof: options
                    .drain_proof
                    .as_deref()
                    .ok_or("missing prior proof")?,
            }),
            _ => return Err("choose one recovery action".into()),
        };
        let unpin = match (
            options.unpin_context,
            options.expected_revision,
            options.expected_digest,
        ) {
            (None, None, None) => None,
            (Some(context), Some(revision), Some(digest)) => Some((
                context,
                quip_runtime::settings::SettingsStamp { revision, digest },
            )),
            _ => return Err("an unpin needs the original context, revision and digest".into()),
        };
        let status = service
            .update_drained(
                DrainRequest {
                    approval: id,
                    digest,
                    launcher: &path,
                    action,
                    expected: if recovery.is_some() {
                        options.recovery_proof.as_deref()
                    } else {
                        options.drain_proof.as_deref()
                    },
                    recovery,
                    unpin: unpin.as_ref().map(|(context_tokens, expected)| DrainUnpin {
                        context_tokens: *context_tokens,
                        expected,
                    }),
                },
                |settings| {
                    crate::daemon_cli::prepare_execution(
                        &paths,
                        settings,
                        std::env::current_exe()?,
                        quip_runtime::settings::CredentialMode::Service,
                    )?;
                    Ok(())
                },
                |candidate, metadata| publish(&path, candidate, Some(metadata)),
            )
            .await?;
        println!("{}", serde_json::to_string_pretty(&status)?);
        return Ok(());
    }
    // Explicit staging and path overrides must still check their own target.
    // Their approvals cannot be fulfilled by an unrelated update.
    let explicit = options.explicit_target();
    // The detached automatic worker can wait independently. A plain
    // command in a chat can stage a build but must never join a waiter.
    let chat = !options.automatic && from_own_chat(&paths);
    if chat && options.wait {
        return Err(self_wait());
    }
    let mut queued_only = false;
    let owner = loop {
        match progress::Session::start(&paths, !options.automatic && !explicit && !chat).await? {
            progress::Session::Owner(owner) => break owner,
            progress::Session::Skip if explicit => break progress::Owner::local(),
            progress::Session::Skip if chat => return Err(self_wait()),
            progress::Session::Skip => return Ok(()),
            progress::Session::Following(stream) => {
                eprintln!("Following the current Quip update. Ctrl-C stops watching.");
                let result = progress::follow_terminal(stream).await?;
                if options.wait && result == QUEUED_BUSY {
                    // The first updater did not request --wait. Compete
                    // only to activate the queued build, never rediscover
                    // or rebuild it. Other waiters follow the winner.
                    queued_only = true;
                    continue;
                }
                println!("{result}");
                return Ok(());
            }
        }
    };
    let result = update(paths, options, &owner.progress, queued_only).await;
    owner
        .finish(match &result {
            Ok(Some(json)) => Ok(json),
            Ok(None) => Err(
                "The automatic update stopped without applying a change. Run quip update again."
                    .into(),
            ),
            Err(error) => Err(error.to_string()),
        })
        .await;
    if let Some(json) = result? {
        println!("{json}");
    }
    Ok(())
}

// A copied model can prevent service startup before an update even
// checks for a new build. Only report a verified local preflight error.
// Never display launchd output, log contents or arbitrary settings errors.
fn explain_startup(
    mut error: ServiceError,
    check: impl FnOnce() -> Option<quip_runtime::settings::SettingsError>,
) -> ServiceError {
    use quip_runtime::{engine::omlx::OmlxError, settings::SettingsError};
    if let ServiceError::ManagerTransition(detail) = &mut error
        && let Some(SettingsError::ManagedOmlx(
            problem @ (OmlxError::StaleReceipt { .. } | OmlxError::ReviewedCodeChanged { .. }),
        )) = check()
    {
        detail.push_str(&format!(" Model check failed. {problem}"));
    }
    error
}

pub(crate) fn explain_service_startup(paths: &RuntimePaths, error: ServiceError) -> ServiceError {
    explain_startup(error, || {
        let snapshot = quip_runtime::settings::SettingsStore::open(&paths.config)
            .ok()?
            .load()
            .ok()?;
        snapshot
            .settings
            .managed_omlx_plan(&paths.config, std::env::current_exe().ok()?)
            .err()
    })
}

async fn update(
    paths: RuntimePaths,
    options: UpdateArgs,
    progress: &progress::Progress,
    queued_only: bool,
) -> Result<Option<String>> {
    if !queued_only
        && may_install_release(&paths, &options)
        && let Some(result) = release_update::update_command(&paths, progress).await
    {
        // The daemon runs the release now, as after a Git activation.
        let (switched, json) = result?;
        if switched {
            after_activation(&paths, progress);
        }
        return Ok(Some(json));
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or("HOME is unset; a user service needs its home directory")?;
    let queue = UpdateQueue::open(&paths)?.ok_or("install a Quip user service before updating")?;
    let running_cli = manager(&paths, &home, std::env::current_exe()?)?;
    let before = running_cli.status().await.map_err(|error| {
        if options.automatic || queued_only {
            return error;
        }
        explain_service_startup(&paths, error)
    })?;
    if !before.installed {
        return Err("install a Quip user service before updating".into());
    }
    if options.automatic && !auto_enabled(&paths) {
        return Ok(None);
    }
    if options.automatic && (!before.enabled || before.inhibited) {
        if before.pending.is_some() {
            running_cli.resume_failed_launchd_restart().await?;
        }
        return Ok(None);
    }
    let discovery = Discovery {
        paths: &paths,
        home: &home,
        queue: &queue,
        progress,
        before: &before,
    };
    let wait_between_turns = options.wait_between_turns();
    let mut source_check;
    let mut follow = None;
    if let (Some(binary), Some(sha256)) = (options.from_binary, options.sha256) {
        let destination = match &options.install_path {
            Some(path) => path.clone(),
            None => default_install_entry(&home)?,
        };
        let install_path = install_entry(&destination, &paths.config)?;
        verify_destination(&install_path, &before)?;
        let source = manager(&paths, &home, binary)?;
        queue.stage_explicit(queue.stamp()?, &sha256, &install_path, |digest| {
            source.stage_update(digest)
        })?;
    } else if !queued_only && (options.automatic || !queue.has_pending()?) {
        source_check = match queue.begin_source_check(options.automatic, quip_runtime::now_ms()) {
            Ok(Some(guard)) => guard,
            Ok(None) => return Ok(None),
            Err(UpdateQueueError::Busy) if options.automatic => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        if !queue.has_pending()? {
            let destination = match &options.install_path {
                Some(path) => path.clone(),
                None => default_install_entry(&home)?,
            };
            let automatic = options.automatic.then_some(&mut source_check);
            if let Some(staged) = discovery.discover(&destination, automatic, None).await?
                && options.automatic
            {
                follow = Some((&mut source_check, staged));
            }
        }
    }
    // Ask the daemon to leave a gap between scheduled turns while a
    // live updater can activate a verified candidate.
    let _waiting_for_turn = wait_between_turns.then(|| queue.announce_wait());
    let mut waiting = None;
    loop {
        if options.automatic && !auto_enabled(&paths) {
            return Ok(None);
        }
        let busy_hint = wait_between_turns && discovery.busy(&running_cli, None).await;
        let result = if busy_hint {
            Err(ServiceError::Busy("the daemon is working".into()).into())
        } else {
            apply(
                &queue,
                &running_cli,
                &paths,
                &home,
                options.install_path.as_deref(),
                options.automatic,
                waiting.is_none().then_some(progress),
            )
            .await
        };
        match result {
            Ok(Some(status)) => {
                drop(waiting);
                after_activation(&paths, progress);
                return Ok(Some(serde_json::to_string_pretty(&status)?));
            }
            Ok(None) => {
                return Ok(Some(r#"{"state":"up_to_date"}"#.into()));
            }
            Err(error) if busy(error.as_ref()) && options.wait => {
                if waiting.is_none() {
                    progress.write(
                        b"Waiting for active turns and background jobs to finish and temporary chats to close before restarting Quip.\n",
                    );
                    waiting = Some(progress.start(Phase::Waiting));
                }
                tokio::select! {
                    _ = async {
                        // A service lock or a stop in progress can also
                        // return Busy. Never delay recovery for a build.
                        if busy_hint
                            && let Some((check, staged)) = &mut follow
                            && check.refresh_due(quip_runtime::now_ms()).unwrap_or(false)
                        {
                            drop(waiting.take());
                            let id = staged.approval.id;
                            refresh_while_busy(
                                discovery.refresh(check, staged),
                                async || auto_enabled(&paths) && discovery.busy(&running_cli, Some(id)).await,
                                IDLE_POLL,
                                SOURCE_CHECK_INTERVAL,
                            ).await;
                            waiting = Some(progress.start(Phase::Waiting));
                        } else {
                            tokio::time::sleep(IDLE_POLL).await;
                        }
                    } => {}
                    signal = tokio::signal::ctrl_c() => {
                        signal?;
                        return Err("update is queued for the next attempt".into());
                    }
                }
            }
            Err(error) if busy(error.as_ref()) => {
                return Ok(Some(QUEUED_BUSY.into()));
            }
            Err(error) => return Err(error),
        }
    }
}

/// What the activated daemon's capacity means for chats when it has no
/// measurement for this host: a conservative ceiling, compaction above it,
/// and `quip probe` to measure (design section 6.4 and Q16).
fn capacity_notice(paths: &RuntimePaths) -> Option<String> {
    let settings = quip_runtime::settings::SettingsStore::open(&paths.config)
        .ok()?
        .load()
        .ok()?
        .settings;
    CapacityView::read(&settings, &paths.state, &paths.config)?.update_notice()
}

/// Activation never starts a measurement or asks for input. A user who
/// explicitly enabled capacity notices still sees the status.
fn after_activation(paths: &RuntimePaths, progress: &progress::Progress) {
    // The updater is still the old binary and can outlive the launching
    // terminal. Refresh embedded skills on the next eligible new client.
    if let Some(notice) = capacity_notice(paths) {
        progress.write(format!("{notice}\n").as_bytes());
    }
}

/// Git or Cargo may stall. The queued build can still go live as soon as
/// the daemon is idle. Dropping the optional build also stops its children.
async fn refresh_while_busy(
    refresh: impl Future<Output = ()>,
    mut busy: impl AsyncFnMut() -> bool,
    poll: Duration,
    limit: Duration,
) {
    let until_idle = async {
        loop {
            tokio::time::sleep(poll).await;
            if !busy().await {
                break;
            }
        }
    };
    tokio::select! {
        _ = refresh => {}
        _ = until_idle => {}
        _ = tokio::time::sleep(limit) => {}
    }
}

struct Discovery<'a> {
    paths: &'a RuntimePaths,
    home: &'a Path,
    queue: &'a UpdateQueue,
    before: &'a ServiceStatus,
    progress: &'a progress::Progress,
}

struct StagedSource {
    installation: source_update::Installation,
    revision: String,
    approval: QueuedUpdate,
}

impl Discovery<'_> {
    async fn busy(
        &self,
        manager: &ServiceManager,
        expected: Option<quip_types::CommandId>,
    ) -> bool {
        let Ok(Some((id, digest))) = self.queue.pending_approval() else {
            return false;
        };
        expected.is_none_or(|expected| expected == id) && manager.update_busy(&digest).await
    }

    /// Only the automatic process which queued this build can refresh it.
    /// A failed lookup or build leaves the previously verified build usable.
    async fn refresh(&self, check: &mut SourceUpdateCheck<'_>, staged: &mut StagedSource) {
        let Some(destination) = staged.approval.install_path.as_deref() else {
            return;
        };
        match self.discover(destination, Some(check), Some(staged)).await {
            Ok(Some(newer)) => *staged = newer,
            Ok(None) => {}
            Err(_) => self.progress.write(
                b"Could not refresh the queued update. Quip will retry the pending approval.\n",
            ),
        }
    }

    async fn discover(
        &self,
        destination: &Path,
        automatic: Option<&mut SourceUpdateCheck<'_>>,
        previous: Option<&StagedSource>,
    ) -> Result<Option<StagedSource>> {
        let paths = self.paths;
        let progress = self.progress;
        let destination = install_entry(destination, &paths.config)?;
        let stamp = if let Some(previous) = previous {
            Some(previous.approval.id)
        } else {
            let stamp = self.queue.stamp()?;
            if self.queue.has_pending()? {
                return Ok(None);
            }
            stamp
        };
        let Some(installation) = source_update::Installation::detect(&destination, &paths.config)?
        else {
            return Ok(None);
        };
        if previous.is_some_and(|old| old.installation != installation) {
            return Ok(None);
        }
        verify_destination(&destination, self.before)?;
        let revision = progress
            .during(Phase::Checking, source_update::latest())
            .await?;
        if installation.revision() == revision {
            // The updater that installed this revision may predate the
            // tools. Backfill on a later ordinary source check, away from
            // chat startup and never while refreshing a queued build.
            if previous.is_none()
                && self.before.enabled
                && !self.before.inhibited
                && (automatic.is_none() || auto_enabled(paths))
                && self.queue.stamp().ok() == Some(stamp)
                && matches!(self.queue.has_pending(), Ok(false))
            {
                let cancel = quip_models::download::DownloadCancellation::new();
                let tools = quip_runtime::utilities::provision(&paths.state, &cancel);
                if progress.during(Phase::Checking, tools).await.is_err() {
                    progress.write(format!("{}\n", crate::utility_cli::UNAVAILABLE).as_bytes());
                }
            }
            return Ok(None);
        }
        if previous.is_some_and(|old| old.revision == revision) {
            return Ok(None);
        }
        progress.write(format!("Building Quip at {}\n", &revision[..12]).as_bytes());
        let notice = self.queue.announce_build();
        let (candidate, elapsed) = progress
            .build(
                paths,
                timing::BuildKind::Source,
                installation.build(&revision),
            )
            .await?;
        drop(notice);
        timing::remember(paths, timing::BuildKind::Source, elapsed);
        // A local Cargo reinstall, manual update, or settings change can win
        // while Cargo compiles. Check the source, launcher and build flags.
        let current = source_update::Installation::detect(&destination, &paths.config)?;
        if current.as_ref() != Some(&installation) {
            return Err("the installed Quip source changed during the build".into());
        }
        let source = manager(paths, self.home, candidate.executable)?;
        let status = source.status().await?;
        verify_destination(&destination, &status)?;
        if automatic.is_some() && (!auto_enabled(paths) || !status.enabled || status.inhibited) {
            return Ok(None);
        }
        if previous.is_some_and(|old| old.approval.sha256 == candidate.sha256) {
            return Err("the new revision produced the already queued binary".into());
        }
        installation.record_candidate(&revision, &candidate.sha256)?;
        let stage = |digest: &str| source.stage_update(digest);
        let approval = if let Some(check) = automatic {
            check.stage_automatic(stamp, &candidate.sha256, &destination, stage)?
        } else {
            self.queue
                .stage_for_install(stamp, &candidate.sha256, Some(&destination), stage)?
        };
        Ok(Some(StagedSource {
            installation,
            revision,
            approval,
        }))
    }
}

pub(crate) fn manager(
    paths: &RuntimePaths,
    home: &Path,
    executable: PathBuf,
) -> Result<ServiceManager> {
    Ok(ServiceManager::new(
        ServiceSpec::for_current_user(paths.clone(), executable, home.to_owned())?,
        Arc::new(SystemCommandRunner),
    )?)
}

async fn apply(
    queue: &UpdateQueue,
    installed: &ServiceManager,
    paths: &RuntimePaths,
    home: &Path,
    requested_path: Option<&Path>,
    automatic: bool,
    progress: Option<&progress::Progress>,
) -> Result<Option<ServiceStatus>> {
    let Some(claim) = queue.claim(|digest| installed.staged_update(digest))? else {
        return Ok(None);
    };
    let _installing = progress.map(|p| p.start(Phase::Installing));
    let queued = claim.candidate().install_path.as_deref();
    // A queue created by an older CLI used ~/.local/bin/quip unless the caller
    // supplied --install-path. Its record does not identify the command.
    let legacy = home.join(".local/bin/quip");
    let destination = install_entry(requested_path.or(queued).unwrap_or(&legacy), &paths.config)?;
    if queued.is_some_and(|path| path != destination) {
        return Err("the requested PATH entry differs from the queued update".into());
    }
    let before = installed.status().await?;
    let entry = verify_destination(&destination, &before)?;
    let candidate = &claim.candidate().executable;
    // The setting or service can change during inspection. A transaction
    // already in progress or a launcher-only repair still needs to finish.
    if automatic
        && before.pending.is_none()
        && before.executable.as_ref() != Some(candidate)
        && (!before.enabled || before.inhibited || !auto_enabled(paths))
    {
        return Err("automatic updates were paused. The build is still queued".into());
    }
    let status = manager(paths, home, candidate.clone())?.update().await?;
    if status.pending.is_some() || status.executable.as_ref() != Some(candidate) {
        return Err("service did not activate the queued executable".into());
    }
    publish(&destination, candidate, entry.as_ref())?;
    claim.complete()?;
    Ok(Some(status))
}

pub(crate) fn busy(error: &(dyn std::error::Error + 'static)) -> bool {
    matches!(
        error.downcast_ref::<ServiceError>(),
        Some(ServiceError::Busy(_))
    ) || matches!(
        error.downcast_ref::<UpdateQueueError>(),
        Some(UpdateQueueError::Busy | UpdateQueueError::Service(ServiceError::Busy(_)))
    )
}

pub(crate) fn default_install_entry(home: &Path) -> io::Result<PathBuf> {
    let search = std::env::var_os("PATH");
    let cargo_root = std::env::var_os("CARGO_INSTALL_ROOT")
        .or_else(|| std::env::var_os("CARGO_HOME"))
        .map_or_else(|| home.join(".cargo"), PathBuf::from);
    let local = home.join(".local/bin/quip");
    let path = search
        .as_deref()
        .into_iter()
        .flat_map(std::env::split_paths)
        .map(|dir| dir.join("quip"))
        .chain([cargo_root.join("bin/quip"), local.clone()])
        .find(|path| {
            path.is_file() && rustix::fs::access(path, rustix::fs::Access::EXEC_OK).is_ok()
        })
        .unwrap_or(local);
    std::path::absolute(path)
}

fn install_entry(path: &Path, config: &Path) -> Result<PathBuf> {
    if !path.is_absolute() || path.file_name().is_none() {
        return Err("the Quip PATH entry must be an absolute file path".into());
    }
    // Preserve the launcher symlink itself and bind a queued approval to its
    // directory even if PATH or a symlink in a parent directory changes.
    let parent = path
        .parent()
        .expect("absolute file path has a parent")
        .canonicalize()?;
    if parent.starts_with(config.canonicalize()?.join("service/bin")) {
        return Err("choose a PATH entry outside the service generation store".into());
    }
    Ok(parent.join(path.file_name().expect("checked above")))
}

fn verify_destination(path: &Path, status: &ServiceStatus) -> Result<Option<Metadata>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    for executable in [&status.executable, &status.previous_executable]
        .into_iter()
        .flatten()
    {
        let expected = fs::metadata(executable)?;
        if metadata.uid() != expected.uid() {
            continue;
        }
        if metadata.is_symlink() && fs::canonicalize(path)? == *executable {
            return Ok(Some(metadata));
        }
        if metadata.is_file()
            && metadata.len() == expected.len()
            && files_match(path, executable, expected.len())?
        {
            return Ok(Some(metadata));
        }
    }
    Err("the Quip PATH entry does not match this service's installed binary".into())
}

fn files_match(left: &Path, right: &Path, length: u64) -> io::Result<bool> {
    let (mut left, mut right) = (File::open(left)?, File::open(right)?);
    let (mut a, mut b) = ([0; 16 * 1024], [0; 16 * 1024]);
    let mut remaining = length;
    while remaining > 0 {
        let read = remaining.min(a.len() as u64) as usize;
        left.read_exact(&mut a[..read])?;
        right.read_exact(&mut b[..read])?;
        if a[..read] != b[..read] {
            return Ok(false);
        }
        remaining -= read as u64;
    }
    Ok(left.read(&mut a[..1])? == 0 && right.read(&mut b[..1])? == 0)
}

pub(crate) fn publish(path: &Path, candidate: &Path, before: Option<&Metadata>) -> io::Result<()> {
    let directory = path
        .parent()
        .ok_or_else(|| io::Error::other("Quip PATH entry has no parent directory"))?;
    let Some(before) = before else {
        symlink(candidate, path)?;
        File::open(directory)?.sync_all()?;
        return Ok(());
    };
    let temporary = tempfile::Builder::new()
        .prefix(".quip-update-")
        .tempdir_in(directory)?;
    let staged = temporary.path().join("quip");
    symlink(candidate, &staged)?;
    let current = match fs::symlink_metadata(path) {
        Ok(metadata) => Some(metadata),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    let identity = |metadata: &Metadata| {
        (
            metadata.dev(),
            metadata.ino(),
            metadata.ctime(),
            metadata.ctime_nsec(),
        )
    };
    if Some(identity(before)) != current.as_ref().map(identity) {
        return Err(io::Error::other(
            "the Quip PATH entry changed while the daemon was updating",
        ));
    }
    fs::rename(staged, path)?;
    File::open(directory)?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_stalled_refresh_yields_the_verified_update_to_an_idle_daemon() {
        use std::os::unix::fs::DirBuilderExt;
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let paths = RuntimePaths::new(base.join("state"), base.join("config")).unwrap();
        for directory in [&paths.state, &paths.config] {
            fs::DirBuilder::new().mode(0o700).create(directory).unwrap();
        }
        let queue = UpdateQueue::open(&paths).unwrap().unwrap();
        let mut check = queue.begin_source_check(true, 0).unwrap().unwrap();
        let launcher = base.join("bin/quip");
        let staged = |hash: &str| Ok(paths.config.join("service/bin").join(hash).join("quip"));
        let verified = check
            .stage_automatic(None, &"a".repeat(64), &launcher, staged)
            .unwrap();
        assert!(check.refresh_due(300_000).unwrap());
        let mut polls = 0;
        let build = async {
            std::future::pending::<()>().await;
            check
                .stage_automatic(Some(verified.id), &"b".repeat(64), &launcher, staged)
                .unwrap();
        };
        refresh_while_busy(
            build,
            async || {
                polls += 1;
                polls < 3
            },
            Duration::from_millis(1),
            Duration::from_secs(5),
        )
        .await;
        assert_eq!(polls, 3);
        let claim = queue.claim(staged).unwrap().unwrap();
        assert_eq!(claim.candidate(), &verified);
        claim.complete().unwrap();
        assert!(!check.refresh_due(600_000).unwrap());
    }

    #[tokio::test]
    async fn an_optional_refresh_is_bounded_even_during_continuous_work() {
        let mut completed = false;
        let job = async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            completed = true;
        };
        refresh_while_busy(
            job,
            async || true,
            Duration::from_millis(1),
            Duration::from_millis(5),
        )
        .await;
        assert!(!completed);
        refresh_while_busy(
            async { completed = true },
            async || true,
            IDLE_POLL,
            SOURCE_CHECK_INTERVAL,
        )
        .await;
        assert!(completed);
    }

    #[test]
    fn stalled_updates_show_only_confirmed_model_repairs() {
        use quip_runtime::{engine::omlx::OmlxError, settings::SettingsError};
        let transition = || ServiceError::ManagerTransition("waiting".into());
        let error = explain_startup(transition(), || {
            Some(SettingsError::ManagedOmlx(OmlxError::StaleReceipt {
                model: "qwen4-abliterated",
            }))
        });
        assert!(
            error
                .to_string()
                .contains("quip models verify qwen4-abliterated")
        );
        assert_eq!(
            explain_startup(transition(), || Some(SettingsError::Invalid("private"))).to_string(),
            transition().to_string()
        );
        let busy = ServiceError::Busy("busy".into());
        assert!(matches!(
            explain_startup(busy, || panic!()),
            ServiceError::Busy(_)
        ));
    }

    #[tokio::test]
    async fn the_drain_decision_precedes_execution_checks() {
        use clap::Parser;
        use quip_runtime::settings::{
            AuthReference, ExecutionSettings, ExternalQwenSettings, Settings, SettingsStore,
        };
        use std::os::unix::fs::PermissionsExt;
        #[derive(Parser)]
        struct Test {
            #[command(flatten)]
            options: UpdateArgs,
        }
        let root = tempfile::tempdir().unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        SettingsStore::open(&paths.config)
            .unwrap()
            .initialize(Settings {
                execution: ExecutionSettings::ExternalQwen(ExternalQwenSettings {
                    auth: Some(AuthReference::Environment {
                        name: "TEST_AUTH".into(),
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .unwrap();
        assert!(
            crate::daemon_cli::preflight_start(&paths)
                .unwrap_err()
                .to_string()
                .contains("foreground-only")
        );
        // The wrong candidate must fail the ownership check before attempting
        // to use any saved credentials. No manager command can run.
        let other = root.path().join("other");
        fs::write(&other, b"other").unwrap();
        fs::set_permissions(&other, fs::Permissions::from_mode(0o700)).unwrap();
        for action in ["--activate-drained", "--cancel-drained"] {
            let args = Test::parse_from([
                "test",
                action,
                &quip_types::CommandId::new().to_string(),
                "--drain-proof",
                "proof",
                "--from-binary",
                other.to_str().unwrap(),
                "--sha256",
                "hash",
                "--install-path",
                other.to_str().unwrap(),
            ]);
            let error = run(paths.clone(), args.options).await.unwrap_err();
            assert!(
                matches!(
                    error.downcast_ref::<ServiceError>(),
                    Some(ServiceError::Ownership(_))
                ),
                "{error}"
            );
        }
    }

    #[test]
    fn drained_updates_require_private_candidate_path_digest_and_explicit_action() {
        #[derive(clap::Parser)]
        struct Test {
            #[command(flatten)]
            options: UpdateArgs,
        }
        use clap::Parser as _;
        let id = quip_types::CommandId::new().to_string();
        for flag in [
            "--install-drained",
            "--activate-drained",
            "--cancel-drained",
        ] {
            let mut args = vec!["test", flag, id.as_str()];
            for pair in [
                ["--install-path", "/bin/quip"],
                ["--from-binary", "/tmp/private"],
                ["--sha256", "abc"],
                ["--drain-proof", "proof"],
            ] {
                assert!(Test::try_parse_from(&args).is_err());
                args.extend(pair);
            }
            assert!(Test::try_parse_from(&args).is_ok());
            for other in ["--automatic", "--wait"] {
                assert!(Test::try_parse_from(args.iter().copied().chain([other])).is_err());
            }
        }
    }

    #[test]
    fn drain_review_and_changes_are_disjoint() {
        #[derive(clap::Parser)]
        struct Test {
            #[command(flatten)]
            options: UpdateArgs,
        }
        use clap::Parser as _;
        let id = quip_types::CommandId::new().to_string();
        let mut args = vec![
            "test",
            "--install-path",
            "/bin/quip",
            "--from-binary",
            "/tmp/new",
            "--sha256",
            "abc",
        ];
        assert!(
            Test::try_parse_from(
                args.iter()
                    .copied()
                    .chain(["--review-drained", id.as_str()])
            )
            .is_ok()
        );
        args.extend(["--drain-proof", "proof"]);
        assert!(Test::try_parse_from(&args).is_err());
        assert!(
            Test::try_parse_from(
                args.iter()
                    .copied()
                    .chain(["--review-drained", id.as_str()])
            )
            .is_err()
        );
        args.extend(["--install-drained", id.as_str()]);
        assert!(
            Test::try_parse_from(
                args.iter()
                    .copied()
                    .chain(["--activate-drained", id.as_str()])
            )
            .is_err()
        );
    }

    #[test]
    fn unpin_requires_a_drain_and_the_complete_original_stamp() {
        #[derive(clap::Parser)]
        struct Test {
            #[command(flatten)]
            options: UpdateArgs,
        }
        use clap::Parser as _;
        let id = quip_types::CommandId::new().to_string();
        let digest = "0".repeat(64);
        let base = [
            "test",
            "--install-path",
            "/bin/quip",
            "--from-binary",
            "/private/new",
            "--sha256",
            &digest,
        ];
        let edit = [
            "--unpin-context",
            "184320",
            "--expected-revision",
            "1",
            "--expected-digest",
            &digest,
        ];
        assert!(Test::try_parse_from(base.into_iter().chain(edit)).is_err());
        for flag in [
            "--review-drained",
            "--install-drained",
            "--activate-drained",
            "--cancel-drained",
        ] {
            let mut args = base.to_vec();
            args.extend([flag, id.as_str()]);
            if flag != "--review-drained" {
                args.extend(["--drain-proof", &digest]);
            }
            for index in [0, 2, 4] {
                let partial = edit[..index].iter().chain(&edit[index + 2..]).copied();
                assert!(Test::try_parse_from(args.iter().copied().chain(partial)).is_err());
            }
            let options = Test::try_parse_from(args.iter().copied().chain(edit))
                .unwrap()
                .options;
            assert_eq!(options.unpin_context, Some(184320));
            assert_eq!(options.expected_revision, Some(1));
            assert_eq!(options.expected_digest.as_ref(), Some(&digest));
        }
    }

    #[test]
    fn recovery_needs_a_separate_review_and_one_failed_drain() {
        #[derive(clap::Parser)]
        struct Test {
            #[command(flatten)]
            options: UpdateArgs,
        }
        use clap::Parser as _;
        let old = quip_types::CommandId::new().to_string();
        let fresh = quip_types::CommandId::new().to_string();
        let base = [
            "test",
            "--install-path",
            "/bin/quip",
            "--from-binary",
            "/private/fix",
            "--sha256",
            "hash",
            "--drain-proof",
            "old",
        ];
        assert!(
            Test::try_parse_from(base.into_iter().chain(["--review-recovery", &fresh])).is_err()
        );
        for kind in ["--abandon-drain", "--repair-drain"] {
            let args = base.into_iter().chain([kind, old.as_str()]);
            assert!(Test::try_parse_from(args.clone()).is_err());
            let review = args.clone().chain(["--review-recovery", &fresh]);
            assert!(Test::try_parse_from(review.clone()).is_ok());
            assert!(
                Test::try_parse_from(review.clone().chain(["--recovery-proof", "proof"])).is_err()
            );
            assert!(Test::try_parse_from(review.chain(["--install-drained", &old])).is_err());
            let apply = args.chain(["--recover-drained", &fresh]);
            assert!(Test::try_parse_from(apply.clone()).is_err());
            let complete = apply.chain(["--recovery-proof", "proof"]);
            assert!(Test::try_parse_from(complete.clone()).is_ok());
            assert!(Test::try_parse_from(complete.chain(["--wait"])).is_err());
        }
    }

    #[test]
    fn ordinary_repair_requires_an_explicit_candidate_and_separate_approval() {
        #[derive(clap::Parser)]
        struct Test {
            #[command(flatten)]
            _options: UpdateArgs,
        }
        use clap::Parser as _;
        let prior = quip_types::CommandId::new().to_string();
        let fresh = quip_types::CommandId::new().to_string();
        let base = [
            "test",
            "--install-path",
            "/bin/quip",
            "--from-binary",
            "/private/fix",
            "--sha256",
            "new",
            "--repair-rollback",
            prior.as_str(),
        ];
        let review = ["--review-recovery", fresh.as_str()];
        assert!(Test::try_parse_from(base.into_iter().chain(review)).is_err());
        let full = base.into_iter().chain(["--failed-sha256", "failed"]);
        assert!(Test::try_parse_from(full.clone()).is_err());
        assert!(Test::try_parse_from(full.clone().chain(review)).is_ok());
        let apply = full.chain(["--publish-recovery", fresh.as_str()]);
        assert!(Test::try_parse_from(apply.clone()).is_err());
        let approved = apply.chain(["--recovery-proof", "proof"]);
        assert!(Test::try_parse_from(approved.clone()).is_ok());
        for extra in [
            &["--wait"][..],
            &["--automatic"],
            &["--drain-proof", "other"],
            &["--repair-drain", prior.as_str()],
            &["--activate-drained", fresh.as_str()],
        ] {
            assert!(Test::try_parse_from(approved.clone().chain(extra.iter().copied())).is_err());
        }
    }

    fn options(automatic: bool, from_binary: Option<&str>) -> UpdateArgs {
        UpdateArgs {
            from_binary: from_binary.map(PathBuf::from),
            sha256: from_binary.map(|_| "0".repeat(64)),
            install_path: None,
            review_drained: None,
            review_recovery: None,
            recover_drained: None,
            abandon_drain: None,
            repair_drain: None,
            repair_rollback: None,
            failed_sha256: None,
            recovery_proof: None,
            unpin_context: None,
            expected_revision: None,
            expected_digest: None,
            cancel_drained: None,
            drain_proof: None,
            install_drained: None,
            activate_drained: None,
            wait: true,
            automatic,
        }
    }

    #[test]
    fn only_a_manual_update_with_nothing_queued_installs_a_release() {
        use std::{
            io::Write,
            os::unix::fs::{DirBuilderExt, OpenOptionsExt},
        };
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let paths = RuntimePaths::new(base.join("state"), base.join("config")).unwrap();
        assert!(may_install_release(&paths, &options(false, None)));
        for directory in [&paths.state, &paths.config] {
            fs::DirBuilder::new().mode(0o700).create(directory).unwrap();
        }
        let manual = options(false, None);
        assert!(may_install_release(&paths, &manual));
        // The background process and a staged binary never build one.
        assert!(!may_install_release(&paths, &options(true, None)));
        assert!(!may_install_release(
            &paths,
            &options(false, Some("/build/quip"))
        ));
        let mut explicit = options(false, None);
        explicit.install_path = Some(base.join("other/bin/quip"));
        assert!(!may_install_release(&paths, &explicit));
        let queue = |contents: &[u8]| {
            fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(paths.config.join("pending-update.json"))
                .unwrap()
                .write_all(contents)
                .unwrap();
        };
        let record = |pending: bool| {
            serde_json::to_vec(&serde_json::json!({
                "version": 1,
                "state": paths.state,
                "config": paths.config,
                "latest": { "id": quip_types::CommandId::new(), "sha256": "0".repeat(64) },
                "pending": pending,
            }))
            .unwrap()
        };
        queue(&record(false));
        assert!(may_install_release(&paths, &manual));
        // A queued update applies first, and so may one this cannot read.
        queue(&record(true));
        assert!(!may_install_release(&paths, &manual));
        queue(b"{not json");
        assert!(!may_install_release(&paths, &manual));
    }

    #[test]
    fn cli_publication_refuses_a_path_replaced_during_service_activation() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("quip");
        let candidate = directory.path().join("candidate");
        fs::write(&path, "installed").unwrap();
        let before = fs::symlink_metadata(&path).unwrap();
        let replacement = directory.path().join("replacement");
        fs::write(&replacement, "unrelated").unwrap();
        fs::rename(&replacement, &path).unwrap();
        assert!(publish(&path, &candidate, Some(&before)).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "unrelated");
        assert!(publish(&path, &candidate, None).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "unrelated");
    }
}
