//! Explicit systemd migration. Publish the verified generation with startup
//! inhibited. A second, matching approval authorizes the first journal write.
use super::*;

mod recovery;
use crate::{
    settings::{
        ExecutionSettings, Settings, SettingsActivation, SettingsSnapshot, SettingsStamp,
        SettingsStore, SetupSettings,
    },
    update_queue::{DrainState, UpdateQueue, UpdateQueueError},
};
use recovery::retry;
pub use recovery::{DrainRecovery, RecoveryKind};
use std::{
    fs::{self, File, Metadata},
    io,
    os::unix::fs::MetadataExt,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Step {
    Install,
    Unpinning,
    Published,
    Starting,
    Cancelling,
    Recovering,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DrainAction {
    Review,
    Install,
    Activate,
    Cancel,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct DrainUnpin<'a> {
    pub context_tokens: u32,
    pub expected: &'a SettingsStamp,
}

#[derive(Clone, Copy)]
pub struct DrainRequest<'a> {
    pub action: DrainAction,
    pub approval: CommandId,
    pub digest: &'a str,
    pub launcher: &'a Path,
    pub expected: Option<&'a str>,
    pub unpin: Option<DrainUnpin<'a>>,
    pub recovery: Option<DrainRecovery<'a>>,
}

#[derive(Serialize)]
pub struct DrainResponse {
    pub drain_proof: String,
    /// The only temporary predecessor registration this approval permits.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pause_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovery_proof: Option<String>,
    pub prior_stamp: Option<CommandId>,
    pub settings_before: SettingsStamp,
    pub settings_target: SettingsStamp,
    pub unpin_context: Option<u32>,
    pub candidate_sha256: String,
    pub launcher_directory: (u64, u64),
    pub launcher_entry: (u64, u64, i64, i64),
    #[serde(flatten)]
    pub status: ServiceStatus,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Drain {
    step: Step,
    approval: CommandId,
    sha256: String,
    install_path: PathBuf,
    source: PathBuf,
    directory: (u64, u64),
    entry: (u64, u64, i64, i64),
    instance: CommandId,
    stamp: Option<CommandId>,
    settings: SettingsStamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unpin: Option<Unpin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    recovery: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pause_sha256: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Unpin {
    context_tokens: u32,
    target: SettingsStamp,
}

/// Documents stay in memory under the settings lock. The persisted approval
/// contains only the original and predicted stamps and the exact context pin.
struct UnpinWrite<'a> {
    lock: &'a SettingsActivation,
    prepared: Option<SetupSettings>,
}

enum Publication<'a> {
    Drain(Option<UnpinWrite<'a>>),
    Repair(crate::StateGuard),
}

fn prepare_unpin(
    lock: &SettingsActivation,
    saved: &SettingsSnapshot,
    context_tokens: u32,
) -> ServiceResult<(SetupSettings, SettingsSnapshot)> {
    let mut desired = saved.settings.clone();
    let ExecutionSettings::ManagedLlamaCpp(managed) = &mut desired.execution else {
        return Err(mismatch());
    };
    if managed.context_tokens.take() != Some(context_tokens) {
        return Err(mismatch());
    }
    desired.validate().map_err(setup::settings_error)?;
    let prepared = lock
        .prepare(Some(&saved.stamp), desired.clone())
        .map_err(setup::settings_error)?;
    let target = lock
        .desired_snapshot(&prepared)
        .map_err(setup::settings_error)?;
    desired.revision = saved.stamp.revision.checked_add(1).ok_or_else(mismatch)?;
    if target.settings != desired || target.stamp.digest == saved.stamp.digest {
        return Err(mismatch());
    }
    Ok((prepared, target))
}

impl UnpinWrite<'_> {
    fn apply(&self, layout: &Layout, drain: &Drain) -> ServiceResult<()> {
        let actual = policy(layout)?;
        match &self.prepared {
            Some(prepared) if actual == drain.settings => {
                if &self
                    .lock
                    .desired_stamp(prepared)
                    .map_err(setup::settings_error)?
                    != drain.target()
                {
                    return Err(mismatch());
                }
                self.lock.apply(prepared).map_err(setup::settings_error)?;
            }
            None if &actual == drain.target() => {}
            _ => return Err(mismatch()),
        }
        // On retry even an exact match might be from an interrupted rename.
        // Recheck the pinned directory and make the file and entry durable.
        let config = &layout.identity.config;
        let verify = || {
            let bytes = self
                .lock
                .current()
                .map_err(setup::settings_error)?
                .ok_or_else(mismatch)?;
            if ownership::hash(bytes.as_bytes()) != drain.target().digest
                || &policy(layout)? != drain.target()
            {
                return Err(mismatch());
            }
            Ok(())
        };
        verify()?;
        ownership::open_private(&config.join("settings.toml"))?.sync_all()?;
        #[cfg(test)]
        if FAIL_SETTINGS_SYNC.replace(false) {
            return Err(io::Error::other("interrupted settings sync").into());
        }
        File::open(config)?.sync_all()?;
        verify()
    }
}

fn parent_identity(path: &Path) -> ServiceResult<(u64, u64)> {
    let parent = path.parent().ok_or_else(mismatch)?;
    let stat = fs::metadata(parent)?;
    if parent.canonicalize()? != parent
        || !stat.is_dir()
        || stat.mode() & 0o022 != 0
        || stat.uid() != rustix::process::geteuid().as_raw()
    {
        return Err(mismatch());
    }
    Ok((stat.dev(), stat.ino()))
}

/// Tests use a simulated manager with synthetic process IDs.
fn process_image(path: &Path, digest: &str, pid: u32) -> ServiceResult<()> {
    if cfg!(test) {
        return ownership::verify_recovery_cli(path, digest);
    }
    ownership::verify_process(path, digest, pid)
}

#[cfg(test)]
std::thread_local! {
    pub(super) static EXPIRE_RETRY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(super) static RECOVERY_AT: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
    pub(super) static CANCEL_AT: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
    pub(super) static FAIL_SETTINGS_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn mismatch() -> ServiceError {
    ServiceError::Ownership("the drained update requires its original approval, launcher, service, settings and engine inhibition".into())
}

fn queue_error(error: UpdateQueueError) -> ServiceError {
    match error {
        UpdateQueueError::Busy => ServiceError::Busy(error.to_string()),
        _ => ServiceError::Degraded(error.to_string()),
    }
}

fn entry(metadata: &Metadata) -> (u64, u64, i64, i64) {
    (
        metadata.dev(),
        metadata.ino(),
        metadata.ctime(),
        metadata.ctime_nsec(),
    )
}

fn policy(layout: &Layout) -> ServiceResult<SettingsStamp> {
    let state = &layout.identity.state;
    if !crate::engine::read_engine_intent(state).is_ok_and(|i| i.is_inhibited())
        || crate::capacity::read_probe_run(state)?.is_some_and(|run| !run.phase.is_finished())
    {
        return Err(mismatch());
    }
    let settings = SettingsStore::open(&layout.identity.config)
        .and_then(|store| store.load())
        .map_err(|e| ServiceError::Invalid(e.to_string()))?;
    Ok(settings.stamp)
}

fn applied(layout: &Layout, identity: &DaemonIdentity, stamp: &SettingsStamp) -> ServiceResult<()> {
    let record = SettingsStore::open(&layout.identity.config)
        .and_then(|store| store.load_applied(&layout.identity.state))
        .map_err(|e| ServiceError::Invalid(e.to_string()))?
        .ok_or_else(mismatch)?;
    if record.daemon != *identity || record.has_overrides || record.captured.as_ref() != Some(stamp)
    {
        return Err(mismatch());
    }
    Ok(())
}

fn preflight(paths: &RuntimePaths) -> ServiceResult<()> {
    let database = paths.database();
    let _file = ownership::open_private(&database)?;
    quip_store::preflight_journal(&database).map_err(|error| {
        ServiceError::Degraded(format!("the candidate cannot read the journal: {error}"))
    })
}

fn verify_original(
    layout: &Layout,
    original: &Registration,
    path: &Path,
) -> ServiceResult<Metadata> {
    let digest = generation_digest(&original.executable).ok_or_else(mismatch)?;
    if ownership::verify_staged_executable(layout, digest)? != original.executable {
        return Err(mismatch());
    }
    let metadata = fs::symlink_metadata(path)?;
    if metadata.uid() != layout.identity.uid || metadata.nlink() != 1 {
        return Err(mismatch());
    }
    if metadata.is_symlink() {
        if fs::read_link(path)? != original.executable {
            return Err(mismatch());
        }
    } else {
        ownership::verify_launcher(path, digest)?;
    }
    Ok(metadata)
}

impl Drain {
    pub(super) fn activity(&self) -> &'static str {
        match self.step {
            Step::Install => "draining",
            Step::Unpinning => "unpinning",
            Step::Published => "awaiting_activation",
            Step::Starting => "starting",
            Step::Cancelling => "cancelling",
            Step::Recovering => "recovering",
        }
    }

    fn unpin_request(&self) -> Option<DrainUnpin<'_>> {
        self.unpin.as_ref().map(|change| DrainUnpin {
            context_tokens: change.context_tokens,
            expected: &self.settings,
        })
    }

    fn target(&self) -> &SettingsStamp {
        self.unpin.as_ref().map_or(&self.settings, |u| &u.target)
    }

    fn accepts(&self, stamp: &SettingsStamp) -> bool {
        match self.step {
            Step::Install | Step::Cancelling | Step::Recovering => stamp == &self.settings,
            Step::Unpinning => {
                self.unpin.is_some() && (stamp == &self.settings || stamp == self.target())
            }
            Step::Published | Step::Starting => stamp == self.target(),
        }
    }

    /// The approval covers the immutable decision, independent of retry phase.
    fn decision(&self, update: &PendingUpdate) -> ServiceResult<String> {
        let mut initial = update.clone();
        initial.phase = Phase::Drain(Box::new(Self {
            step: if self.recovery.is_some() {
                Step::Recovering
            } else {
                Step::Install
            },
            ..self.clone()
        }));
        Ok(serde_json::to_string(&initial)?)
    }

    fn published(&self, executable: &Path) -> ServiceResult<bool> {
        let metadata = fs::symlink_metadata(&self.install_path)?;
        Ok(metadata.is_symlink()
            && metadata.uid() == rustix::process::geteuid().as_raw()
            && metadata.nlink() == 1
            && fs::read_link(&self.install_path)? == executable)
    }

    fn verify(&self, layout: &Layout, update: &PendingUpdate) -> ServiceResult<()> {
        verify_candidate(layout, update)?;
        self.check_archive(layout)?;
        if self.pause_sha256.as_ref().is_some_and(|digest| {
            *digest != retry::paused(&update.before.current, self.approval).digest
        }) || layout.generation_executable(&self.sha256) != update.candidate.executable
            || parent_identity(&self.install_path)? != self.directory
            || !self.accepts(&policy(layout)?)
        {
            return Err(mismatch());
        }
        Ok(())
    }
}

impl ServiceManager {
    /// Review the predecessor, then publish and activate with the same proof.
    pub async fn update_drained(
        &self,
        request: DrainRequest<'_>,
        publish: impl FnOnce(&Path, &Metadata) -> io::Result<()>,
    ) -> ServiceResult<DrainResponse> {
        self.update_drained_from(
            request,
            &std::env::current_exe()?,
            |target| {
                crate::engine::ManagedLlamaPlan::preflight(
                    target,
                    &self.spec.paths,
                    self.spec.executable.clone(),
                )
                .map_err(setup::settings_error)?
                .ok_or_else(mismatch)?;
                Ok(())
            },
            publish,
        )
        .await
    }

    pub(super) async fn update_drained_from(
        &self,
        request: DrainRequest<'_>,
        running: &Path,
        check_unpinned: impl FnOnce(&Settings) -> ServiceResult<()>,
        publish: impl FnOnce(&Path, &Metadata) -> io::Result<()>,
    ) -> ServiceResult<DrainResponse> {
        let DrainRequest {
            action,
            approval,
            digest,
            launcher: path,
            expected,
            unpin,
            recovery,
        } = request;
        let activate = action == DrainAction::Activate;
        if self.spec.platform != ServicePlatform::Systemd || running != self.spec.executable {
            return Err(mismatch());
        }
        process_image(running, digest, std::process::id())?;
        let queue = UpdateQueue::open(&self.spec.paths)
            .map_err(queue_error)?
            .ok_or_else(mismatch)?;
        let mut claim = if recovery.is_some() {
            queue.lock_recovery(path)
        } else {
            queue.lock_drain(approval, digest, path)
        }
        .map_err(queue_error)?;
        let layout = ownership::paths(&self.spec, false)?;
        let _operation = ownership::lock(&layout)?;
        setup::require_no_setup(&layout)?;
        chat_import::require_no_chat_import(&layout)?;
        self.verify_cutover_start(&layout).await?;
        let parent = path.parent().ok_or_else(mismatch)?;
        if parent.canonicalize()? != parent
            || parent.starts_with(&layout.directory)
            || path == running
            || !path.is_absolute()
        {
            return Err(mismatch());
        }
        // Match setup's lock order. Keep this lock through any write, approval
        // retirement or readiness check. Daemon startup only reads settings.
        let store = SettingsStore::open(&layout.identity.config).map_err(setup::settings_error)?;
        let settings_lock = store.lock_activation().map_err(setup::settings_error)?;
        let saved = store.load().map_err(setup::settings_error)?;
        if let Some(recovery) = recovery {
            if unpin.is_some()
                || !matches!(action, DrainAction::Review | DrainAction::Install)
                || (action == DrainAction::Review) != expected.is_none()
            {
                return Err(mismatch());
            }
            return self
                .recover_offline(&layout, request, recovery, &mut claim, publish)
                .await;
        }
        let prepared = match unpin {
            Some(change) if action != DrainAction::Cancel && change.expected == &saved.stamp => {
                Some(prepare_unpin(
                    &settings_lock,
                    &saved,
                    change.context_tokens,
                )?)
            }
            _ => None,
        };
        let mut manifest = required(&layout)?;
        let marker = ownership::read_update(&layout)?;
        let needs_marker = marker.is_none();
        let mut update = match (marker, &claim.state) {
            (Some(update), _) if action != DrainAction::Review => update,
            (None, DrainState::Pending(saved))
                if matches!(action, DrainAction::Cancel | DrainAction::Install) =>
            {
                let initial: PendingUpdate = serde_json::from_str(saved)?;
                if initial.before != manifest
                    || !matches!(&initial.phase,Phase::Drain(drain) if drain.step==Step::Install)
                {
                    return Err(mismatch());
                }
                initial
            }
            (None, DrainState::Fresh(stamp)) => {
                if !matches!(action, DrainAction::Review | DrainAction::Install)
                    || manifest.pending.is_some()
                    || !manifest.current.enabled
                    || manifest.current.inhibited
                    || self.render(&layout, &manifest.current.executable)?
                        != manifest.current.contents
                {
                    return Err(mismatch());
                }
                ownership::check_registration(&layout, &manifest)?;
                let view = self.inspect_manager(&layout, Some(&manifest)).await?;
                lifecycle::check_enabled(&view, &manifest)?;
                let live = self
                    .live(&layout, Some(&manifest))
                    .await?
                    .ok_or_else(mismatch)?;
                require_manager_pid(&view, &live.identity)?;
                if !live.admission_open {
                    return Err(mismatch());
                }
                let metadata = verify_original(&layout, &manifest.current, path)?;
                preflight(&self.spec.paths)?;
                process_image(
                    &manifest.current.executable,
                    generation_digest(&manifest.current.executable).ok_or_else(mismatch)?,
                    live.identity.pid,
                )?;
                let executable = layout.generation_executable(digest);
                let contents = self.render(&layout, &executable)?;
                let drain = Drain {
                    step: Step::Install,
                    approval,
                    sha256: digest.to_owned(),
                    install_path: path.to_owned(),
                    directory: parent_identity(path)?,
                    source: running.to_owned(),
                    entry: entry(&metadata),
                    instance: live.identity.instance_id,
                    stamp: *stamp,
                    recovery: None,
                    pause_sha256: Some(retry::paused(&manifest.current, approval).digest),
                    settings: policy(&layout)?,
                    unpin: match unpin {
                        Some(change) => Some(Unpin {
                            context_tokens: change.context_tokens,
                            target: prepared.as_ref().ok_or_else(mismatch)?.1.stamp.clone(),
                        }),
                        None => None,
                    },
                };
                applied(&layout, &live.identity, &drain.settings)?;
                PendingUpdate {
                    version: 1,
                    before: manifest.clone(),
                    restart: false,
                    phase: Phase::Drain(Box::new(drain)),
                    candidate: Registration {
                        executable,
                        digest: ownership::hash(contents.as_bytes()),
                        contents,
                        installed: true,
                        enabled: true,
                        inhibited: true,
                    },
                }
            }
            _ => return Err(mismatch()),
        };
        update.validate(self, &layout)?;
        let Phase::Drain(drain) = update.phase.clone() else {
            return Err(mismatch());
        };
        if drain.approval != approval
            || (drain.recovery.is_some() && action != DrainAction::Activate)
            || drain.unpin_request() != unpin
            || !drain.accepts(&saved.stamp)
            || drain.install_path != path
            || drain.source != running
            || drain.sha256 != digest
            || update.restart
            || !update.before.current.enabled
            || update.before.current.inhibited
            || self.render(&layout, &update.before.current.executable)?
                != update.before.current.contents
            || !matches!(
                (action, drain.step),
                (DrainAction::Review, Step::Install)
                    | (
                        DrainAction::Install,
                        Step::Install | Step::Unpinning | Step::Published
                    )
                    | (DrainAction::Activate, Step::Published | Step::Starting)
                    | (DrainAction::Cancel, Step::Install | Step::Cancelling)
            )
        {
            return Err(mismatch());
        }
        let decision = drain.decision(&update)?;
        let proof = ownership::hash(decision.as_bytes());
        if action != DrainAction::Review && expected != Some(proof.as_str()) {
            return Err(mismatch());
        }
        if unpin.is_some() && action != DrainAction::Cancel {
            let proposed = prepared.as_ref().map_or(&saved, |(_, snapshot)| snapshot);
            if &proposed.stamp != drain.target()
                || !matches!(&proposed.settings.execution, ExecutionSettings::ManagedLlamaCpp(managed) if managed.context_tokens.is_none())
            {
                return Err(mismatch());
            }
            check_unpinned(&proposed.settings)?;
        }
        let prior_stamp = drain.stamp;
        let respond = |status| DrainResponse {
            drain_proof: proof.clone(),
            recovery_proof: None,
            pause_sha256: drain.pause_sha256.clone(),
            prior_stamp,
            settings_before: drain.settings.clone(),
            settings_target: drain.target().clone(),
            unpin_context: unpin.map(|change| change.context_tokens),
            candidate_sha256: digest.to_owned(),
            launcher_directory: drain.directory,
            launcher_entry: drain.entry,
            status,
        };
        if action == DrainAction::Review {
            let status = self.status_from(&layout, &manifest).await?;
            if expected.is_some()
                || status.daemon.as_ref().map(|d| d.instance_id) != Some(drain.instance)
            {
                return Err(mismatch());
            }
            return Ok(respond(status));
        }
        let original = generation_digest(&update.before.current.executable).ok_or_else(mismatch)?;
        match &claim.state {
            DrainState::Fresh(stamp)
                if needs_marker && action == DrainAction::Install && *stamp == drain.stamp =>
            {
                if ownership::stage_executable_with_digest(&layout, running, Some(digest))?
                    != update.candidate.executable
                {
                    return Err(mismatch());
                }
                drain.verify(&layout, &update)?;
                claim.reserve(decision).map_err(queue_error)?;
            }
            DrainState::Pending(recorded) if *recorded == decision => {}
            DrainState::Closed(active)
                if (drain.step == Step::Starting && active == digest)
                    || (drain.step == Step::Cancelling && active == original) => {}
            _ => return Err(mismatch()),
        }
        drain.verify(&layout, &update)?;
        preflight(&self.spec.paths)?;
        if needs_marker {
            ownership::save_update(&layout, &update)?;
        }
        if action == DrainAction::Cancel {
            // No stored ticket, partially committed shutdown, changed registration
            // or uncertain daemon is eligible. Never transfer a shutdown ticket.
            if manifest != update.before
                || entry(&verify_original(&layout, &manifest.current, path)?) != drain.entry
            {
                return Err(mismatch());
            }
            ownership::check_registration(&layout, &manifest)?;
            let view = self.inspect_manager(&layout, Some(&manifest)).await?;
            lifecycle::check_enabled(&view, &manifest)?;
            let live = self
                .live(&layout, Some(&manifest))
                .await?
                .ok_or_else(mismatch)?;
            require_manager_pid(&view, &live.identity)?;
            if !live.admission_open
                || live.operation.as_ref().is_some_and(|op| {
                    !matches!(op.phase, ShutdownPhase::Aborted | ShutdownPhase::Refused)
                })
            {
                return Err(mismatch());
            }
            process_image(&manifest.current.executable, original, live.identity.pid)?;
            applied(&layout, &live.identity, &drain.settings)?;
            let status = self.status_from(&layout, &manifest).await?;
            if status.daemon.as_ref() != Some(&live.identity) || !status.enabled || status.inhibited
            {
                return Err(mismatch());
            }
            if drain.step != Step::Cancelling {
                update.phase = Phase::Drain(Box::new(Drain {
                    step: Step::Cancelling,
                    ..(*drain).clone()
                }));
                ownership::save_update(&layout, &update)?;
            }
            #[cfg(test)]
            if CANCEL_AT.get() == 1 {
                return Err(ServiceError::Degraded("interrupted cancellation".into()));
            }
            if matches!(claim.state, DrainState::Pending(_)) {
                claim.close(original).map_err(queue_error)?;
            }
            #[cfg(test)]
            if CANCEL_AT.get() == 2 {
                return Err(ServiceError::Degraded(
                    "interrupted queue completion".into(),
                ));
            }
            ownership::remove_update(&layout)?;
            return Ok(respond(status));
        }
        if !activate {
            let mut status = self
                .publish_drained(
                    &layout,
                    &mut manifest,
                    &update,
                    &drain,
                    Publication::Drain(unpin.map(|_| UnpinWrite {
                        lock: &settings_lock,
                        prepared: prepared.map(|(write, _)| write),
                    })),
                    publish,
                )
                .await?;
            update.phase = Phase::Drain(Box::new(Drain {
                step: Step::Published,
                ..(*drain).clone()
            }));
            ownership::save_update(&layout, &update)?;
            status.pending = Some("awaiting_activation".into());
            return Ok(respond(status));
        }
        if !update.is_candidate(&manifest)?
            || !drain.published(&update.candidate.executable)?
            || manifest.shutdown_ticket.is_some()
        {
            return Err(mismatch());
        }
        let starting = manifest.pending.as_deref() == Some("starting");
        let inhibited = manifest.current == update.candidate;
        if !manifest.current.enabled
            || (manifest.pending.is_some() && !starting)
            // Readiness can succeed before the queue completes. If the process
            // later dies, a second start records the already active flags.
            || (starting && (inhibited || manifest.operation_before.as_ref().is_none_or(|prior| {
                prior != &update.candidate && prior != &manifest.current
            })))
            || (!starting && manifest.operation_before.is_some())
            || (drain.step == Step::Published && !inhibited)
        {
            return Err(mismatch());
        }
        ownership::check_registration(&layout, &manifest)?;
        let view = self.inspect_manager(&layout, Some(&manifest)).await?;
        lifecycle::check_enabled(&view, &manifest)?;
        if inhibited
            && (view.state != ManagerState::Stopped
                || self.live(&layout, Some(&manifest)).await?.is_some())
        {
            return Err(mismatch());
        }
        if view.state == ManagerState::Running
            && let Some(pid) = view.pid
        {
            process_image(&update.candidate.executable, digest, pid)?;
        }
        if drain.step == Step::Published {
            update.phase = Phase::Drain(Box::new(Drain {
                step: Step::Starting,
                ..(*drain).clone()
            }));
            ownership::save_update(&layout, &update)?;
        }
        // No backward activation after this point. Both the launch path and
        // the registration already name the approved generation.
        drain.verify(&layout, &update)?;
        let status = self.start_managed(&layout, &mut manifest, true).await.map_err(|error| {
            ServiceError::Degraded(format!("drained activation failed ({error}). Preserve the journal. Check the approved generation before retrying --activate-drained with the same proof. Repeated failure requires forward recovery."))
        })?;
        drain.verify(&layout, &update)?;
        if status.pending.is_some()
            || status.inhibited
            || !status.enabled
            || status.daemon.is_none()
            || status.manager_state != ManagerState::Running
            || !drain.published(&update.candidate.executable)?
            || status.executable.as_ref() != Some(&update.candidate.executable)
        {
            return Err(mismatch());
        }
        let identity = status.daemon.as_ref().ok_or_else(mismatch)?;
        applied(&layout, identity, drain.target())?;
        let view = self.inspect_manager(&layout, Some(&manifest)).await?;
        lifecycle::check_enabled(&view, &manifest)?;
        require_manager_pid(&view, identity)?;
        let live = self
            .live(&layout, Some(&manifest))
            .await?
            .ok_or_else(mismatch)?;
        if live.identity != *identity || !live.admission_open {
            return Err(mismatch());
        }
        process_image(&update.candidate.executable, digest, identity.pid)?;
        if matches!(claim.state, DrainState::Pending(_)) {
            claim.close(digest).map_err(queue_error)?;
        }
        ownership::remove_update(&layout)?;
        Ok(respond(status))
    }

    async fn publish_drained(
        &self,
        layout: &Layout,
        manifest: &mut Manifest,
        update: &PendingUpdate,
        drain: &Drain,
        publication: Publication<'_>,
        publish: impl FnOnce(&Path, &Metadata) -> io::Result<()>,
    ) -> ServiceResult<ServiceStatus> {
        let path = &drain.install_path;
        let candidate = &update.candidate;
        let original = &update.before.current;
        let mut stopped = update.before.clone();
        stopped.current.inhibited = true;
        if update.is_original(manifest) {
            let mut expected = update.before.clone();
            if let Some(ticket) = &manifest.shutdown_ticket {
                if !matches!(
                    manifest.pending.as_deref(),
                    Some("stopping" | "committing_stop")
                ) {
                    return Err(mismatch());
                }
                expected.shutdown_ticket = Some(ticket.clone());
                expected.operation_before = Some(original.clone());
                expected.pending = manifest.pending.clone();
                expected.current.inhibited = manifest.current.inhibited;
            }
            if drain.step != Step::Install
                || (*manifest != expected && *manifest != stopped)
                || entry(&verify_original(layout, original, path)?) != drain.entry
            {
                return Err(mismatch());
            }
            if *manifest != stopped {
                if matches!(publication, Publication::Repair(_)) {
                    return Err(mismatch());
                }
                self.drain_inner(layout, manifest, false, Some(drain.instance))
                    .await?;
            }
            if *manifest != stopped {
                return Err(mismatch());
            }
        } else if !update.is_candidate(manifest)?
            || manifest.current != *candidate
            || !matches!(manifest.pending.as_deref(), None | Some("installing"))
            || manifest.shutdown_ticket.is_some()
            || manifest.operation_before.is_some()
        {
            return Err(mismatch());
        }
        let (_offline, unpin) = match publication {
            Publication::Drain(change) => (
                crate::StateGuard::acquire(&self.spec.paths)
                    .map_err(|e| ServiceError::Busy(e.to_string()))?,
                change,
            ),
            Publication::Repair(guard) => (guard, None),
        };
        drain.verify(layout, update)?;
        if *manifest == stopped {
            self.require_settled(layout, manifest).await?;
            ownership::check_registration(layout, manifest)?;
            *manifest = Manifest {
                version: 2,
                drained_generation: Some(update.destination()?),
                current: candidate.clone(),
                previous: Some(original.clone()),
                generation: update.destination()?,
                pending: Some("installing".into()),
                ..stopped
            };
            ownership::save(layout, manifest)?;
            #[cfg(test)]
            if RECOVERY_AT.get() == 5 {
                RECOVERY_AT.set(0);
                return Err(ServiceError::Degraded(
                    "interrupted before registration".into(),
                ));
            }
        }
        if manifest.pending.is_some() {
            if drain.step != Step::Install {
                return Err(mismatch());
            }
            // A reboot can start the previous executable against the new
            // owner. Only the approved before registration may be paused.
            if retry::file(layout, update, drain)? != retry::Unit::Candidate {
                if drain.pause_sha256.is_some() {
                    self.settle_restarts(layout, manifest, update, drain)
                        .await?;
                }
                self.require_settled(layout, manifest).await?;
                if required(layout)? != *manifest
                    || recovery_registration(layout, manifest, Some(&update.before))?
                        != RegistrationFile::Previous
                {
                    return Err(mismatch());
                }
                ownership::activate_file(layout, candidate, false)?;
            }
            // A previous rename may have survived an interrupted directory sync.
            ownership::sync_registration(layout, manifest)?;
            self.inspect_recovery(layout, manifest).await?;
            ownership::check_registration(layout, manifest)?;
            self.reload_manager(layout).await?;
            self.require_settled(layout, manifest).await?;
            ownership::check_registration(layout, manifest)?;
            if required(layout)? != *manifest {
                return Err(mismatch());
            }
            manifest.pending = None;
            ownership::save(layout, manifest)?;
        }
        ownership::check_registration(layout, manifest)?;
        drain.verify(layout, update)?;
        self.require_settled(layout, manifest).await?;
        if !drain.published(&candidate.executable)? {
            let old = verify_original(layout, original, path)?;
            if drain.step != Step::Install || entry(&old) != drain.entry {
                return Err(mismatch());
            }
            publish(&candidate.executable, &old)?;
        }
        // A previous rename may have succeeded before a directory sync error.
        File::open(path.parent().ok_or_else(mismatch)?)?.sync_all()?;
        drain.verify(layout, update)?;
        if let Some(unpin) = unpin
            && drain.step != Step::Published
        {
            if !drain.published(&candidate.executable)? || required(layout)? != *manifest {
                return Err(mismatch());
            }
            // Keep the journal closed. Persist the change boundary *before*
            // touching settings, including on a retry after a lost sync.
            let mut boundary = update.clone();
            boundary.phase = Phase::Drain(Box::new(Drain {
                step: Step::Unpinning,
                ..drain.clone()
            }));
            ownership::save_update(layout, &boundary)?;
            self.require_settled(layout, manifest).await?;
            if required(layout)? != *manifest || !drain.published(&candidate.executable)? {
                return Err(mismatch());
            }
            ownership::check_registration(layout, manifest)?;
            drain.verify(layout, update)?;
            unpin.apply(layout, drain)?;
        }
        self.require_settled(layout, manifest).await?;
        let status = self.status_from(layout, manifest).await?;
        if !drain.published(&candidate.executable)?
            || &policy(layout)? != drain.target()
            || !status.inhibited
            || !status.enabled
            || status.manager_state != ManagerState::Stopped
            || status.daemon.is_some()
        {
            return Err(mismatch());
        }
        Ok(status)
    }
}

/// The service manager may restart a child without an installer. Take no
/// operation lock here. Its holder may be waiting for this very child.
pub(crate) fn migration_entry(
    paths: &RuntimePaths,
    service_id: Option<&str>,
    baseline: Option<&SettingsStamp>,
) -> ServiceResult<bool> {
    let Some(update) = ownership::read_update_in(&paths.config.join("service"))? else {
        return Ok(false);
    };
    let Phase::Drain(drain) = &update.phase else {
        return Ok(false);
    };
    let owner = ownership::candidate(paths)?;
    let spec = ServiceSpec {
        platform: owner.identity.platform,
        home: owner.identity.home.clone(),
        paths: paths.clone(),
        executable: std::env::current_exe()?,
        uid: rustix::process::geteuid().as_raw(),
    };
    let layout = ownership::paths(&spec, false)?;

    let Some(service_id) = service_id else {
        return Err(mismatch());
    };
    let manager = ServiceManager::new(spec, Arc::new(SystemCommandRunner))?;
    update.validate(&manager, &layout)?;
    let manifest = required(&layout)?;
    if manager.spec.platform != ServicePlatform::Systemd
        || update.restart
        || !update.before.current.enabled
        || update.before.current.inhibited
        || manifest.identity.service_id != service_id
        || manifest.current.executable != manager.spec.executable
        || !manifest.current.enabled
        || manifest.current.inhibited
        || manifest.shutdown_ticket.is_some()
        || baseline
            != Some(if manifest == update.before {
                &drain.settings
            } else {
                drain.target()
            })
        || cutover::is_rolling_back(&layout)?
    {
        return Err(mismatch());
    }
    ownership::check_registration(&layout, &manifest)?;
    setup::require_no_setup(&layout)?;
    chat_import::require_no_chat_import(&layout)?;
    // An earlier generation which already understands drains may restart
    // before a ticket exists. Only cancellation can retire that stale approval.
    let active_digest = if manifest == update.before {
        if !matches!(drain.step, Step::Install | Step::Cancelling)
            || entry(&verify_original(
                &layout,
                &manifest.current,
                &drain.install_path,
            )?) != drain.entry
        {
            return Err(mismatch());
        }
        generation_digest(&manifest.current.executable).ok_or_else(mismatch)?
    } else {
        let prior = manifest.operation_before.as_ref();
        let activating = match (manifest.pending.as_deref(), prior) {
            (None, None) => true,
            (Some("starting"), Some(old)) => old == &update.candidate || old == &manifest.current,
            _ => false,
        };
        if drain.step != Step::Starting
            || !update.is_candidate(&manifest)?
            || !drain.published(&manifest.current.executable)?
            || !activating
        {
            return Err(mismatch());
        }
        drain.sha256.as_str()
    };
    drain.verify(&layout, &update)?;
    process_image(&manager.spec.executable, active_digest, std::process::id())?;
    let queue = UpdateQueue::open(paths)
        .map_err(queue_error)?
        .ok_or_else(mismatch)?;
    let decision = drain.decision(&update)?;
    let matched = queue.drain_matches(
        drain.approval,
        &drain.sha256,
        &drain.install_path,
        &decision,
        Some(active_digest),
    );
    // The queue may transition to its completed stamp before the marker
    // disappears. A disappearing marker only releases a still-valid owner.
    let Some(after) = ownership::read_update(&layout)? else {
        if !verify_managed_start(paths, service_id, &manager.spec.executable)? {
            return Err(mismatch());
        }
        return Ok(false);
    };
    let Phase::Drain(next) = &after.phase else {
        return Err(mismatch());
    };
    if next.decision(&after)? != decision
        || !matched.map_err(queue_error)?
        || (manifest != update.before && next.step != Step::Starting)
    {
        return Err(mismatch());
    }
    Ok(true)
}
