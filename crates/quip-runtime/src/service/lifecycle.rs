use super::*;
use std::{future::Future, pin::Pin};

pub type LifecycleFuture<'a, T> = Pin<Box<dyn Future<Output = ServiceResult<T>> + Send + 'a>>;

/// Transport injection keeps service-manager and shutdown failure tests isolated.
pub trait LifecycleControl: Send + Sync {
    fn inspect(&self) -> LifecycleFuture<'_, Option<LifecycleStatus>>;
    fn prepare<'a>(&'a self, ticket: &'a ShutdownTicket) -> LifecycleFuture<'a, LifecycleStatus>;
    fn commit<'a>(&'a self, ticket: &'a ShutdownTicket) -> LifecycleFuture<'a, LifecycleStatus>;
    fn abort<'a>(&'a self, ticket: &'a ShutdownTicket) -> LifecycleFuture<'a, LifecycleStatus>;
    fn receipt<'a>(
        &'a self,
        ticket: &'a ShutdownTicket,
    ) -> LifecycleFuture<'a, Option<ShutdownOperation>>;
}

pub(super) struct SocketLifecycle {
    paths: RuntimePaths,
}
impl SocketLifecycle {
    pub fn new(paths: RuntimePaths) -> Self {
        Self { paths }
    }
    async fn request(&self, command: LifecycleCommand) -> ServiceResult<LifecycleStatus> {
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut client = crate::Client::connect(&self.paths)
                .await
                .map_err(lifecycle_error)?;
            match client
                .request(ClientAction::Lifecycle(command))
                .await
                .map_err(lifecycle_error)?
            {
                ServerResult::Lifecycle(status) => Ok(status),
                _ => Err(ServiceError::Lifecycle(
                    "unexpected daemon lifecycle response".into(),
                )),
            }
        })
        .await
        .map_err(|_| ServiceError::Lifecycle("daemon lifecycle request timed out".into()))?
    }
}
impl LifecycleControl for SocketLifecycle {
    fn inspect(&self) -> LifecycleFuture<'_, Option<LifecycleStatus>> {
        Box::pin(async move {
            tokio::time::timeout(Duration::from_secs(5), async {
                let mut client = match crate::Client::connect(&self.paths).await {
                    Ok(client) => client,
                    Err(crate::RuntimeError::Io(error))
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                        ) =>
                    {
                        return Ok(None);
                    }
                    Err(error) => return Err(lifecycle_error(error)),
                };
                crate::lifecycle_status(&mut client)
                    .await
                    .map(Some)
                    .map_err(lifecycle_error)
            })
            .await
            .map_err(|_| ServiceError::Lifecycle("daemon inspection timed out".into()))?
        })
    }
    fn prepare<'a>(&'a self, ticket: &'a ShutdownTicket) -> LifecycleFuture<'a, LifecycleStatus> {
        Box::pin(self.request(LifecycleCommand::Prepare {
            ticket: ticket.clone(),
        }))
    }
    fn commit<'a>(&'a self, ticket: &'a ShutdownTicket) -> LifecycleFuture<'a, LifecycleStatus> {
        Box::pin(self.request(LifecycleCommand::Commit {
            ticket: ticket.clone(),
        }))
    }
    fn abort<'a>(&'a self, ticket: &'a ShutdownTicket) -> LifecycleFuture<'a, LifecycleStatus> {
        Box::pin(self.request(LifecycleCommand::Abort {
            ticket: ticket.clone(),
        }))
    }
    fn receipt<'a>(
        &'a self,
        ticket: &'a ShutdownTicket,
    ) -> LifecycleFuture<'a, Option<ShutdownOperation>> {
        Box::pin(async move {
            crate::read_shutdown_receipt(&self.paths, ticket).map_err(lifecycle_error)
        })
    }
}
fn lifecycle_error(error: crate::RuntimeError) -> ServiceError {
    ServiceError::Lifecycle(error.to_string())
}
pub(super) const OPERATION_TIMEOUT: Duration = Duration::from_secs(30);
const POLL_INTERVAL: Duration = Duration::from_millis(100);

pub(super) enum StopMode {
    Normal { force: bool },
    Update,
    Drain(CommandId),
}

impl ServiceManager {
    pub(super) async fn start_inner(
        &self,
        layout: &Layout,
        manifest: &mut Manifest,
    ) -> ServiceResult<ServiceStatus> {
        self.start_managed(layout, manifest, false).await
    }

    pub(super) async fn start_managed(
        &self,
        layout: &Layout,
        manifest: &mut Manifest,
        keep_enabled: bool,
    ) -> ServiceResult<ServiceStatus> {
        ownership::check_registration(layout, manifest)?;
        if manifest
            .pending
            .as_deref()
            .is_some_and(|pending| pending != "starting")
        {
            return Err(ServiceError::Degraded(
                "complete or roll back the pending service operation before starting".into(),
            ));
        }
        let view = self.inspect_manager(layout, Some(manifest)).await?;
        if keep_enabled {
            check_enabled(&view, manifest)?;
        }
        if let Some(status) = self.live(layout, Some(manifest)).await? {
            require_manager_pid(&view, &status.identity)?;
            if !status.admission_open || manifest.current.inhibited {
                return Err(ServiceError::Busy(
                    "owned daemon has a pending shutdown; finish stop before start".into(),
                ));
            }
            manifest.pending = None;
            manifest.operation_before = None;
            ownership::save(layout, manifest)?;
            return self.status_from(layout, manifest).await;
        }
        if view.state == ManagerState::Running && manifest.pending.is_none() {
            return Err(ServiceError::Degraded(
                "manager process is live but daemon identity is unavailable".into(),
            ));
        }
        // An SSH-only login cannot bootstrap a desktop registration.
        // Explain how to convert it before recording a start or enabling it.
        view.check_session(&manifest.current)?;
        self.check_journal_start()?;
        // Drained retries can reach this point with the candidate already
        // enabled after a failed start. A live, ready daemon returned above.
        if keep_enabled {
            self.require_settled(layout, manifest).await?;
            ownership::check_registration(layout, manifest)?;
        }
        let before = manifest
            .operation_before
            .clone()
            .unwrap_or_else(|| manifest.current.clone());
        manifest.operation_before = Some(before.clone());
        manifest.current.enabled = true;
        manifest.current.inhibited = false;
        manifest.pending = Some("starting".into());
        ownership::save(layout, manifest)?;
        let result = async {
            if !keep_enabled {
                self.enable_manager(layout, manifest).await?;
            }
            self.activate_manager(layout, manifest).await?;
            let started = tokio::time::Instant::now();
            let mut verification = crate::paths::VerificationWait::default();
            loop {
                if let Some(status) = self.live(layout, Some(manifest)).await? {
                    if !status.admission_open {
                        return Err(ServiceError::Lifecycle(
                            "started daemon has closed admission".into(),
                        ));
                    }
                    match self.inspect_manager(layout, Some(manifest)).await {
                        Ok(view) if view.state == ManagerState::Running => {
                            if keep_enabled {
                                check_enabled(&view, manifest)?;
                            }
                            require_manager_pid(&view, &status.identity)?;
                            #[cfg(test)]
                            if keep_enabled && update::handover::ACTIVATE_AT.get() == 3 {
                                return Err(ServiceError::Degraded(
                                    "interrupted before recording activation".into(),
                                ));
                            }
                            manifest.pending = None;
                            manifest.operation_before = None;
                            ownership::save(layout, manifest)?;
                            return self.status_from(layout, manifest).await;
                        }
                        Ok(_) | Err(ServiceError::ManagerTransition(_)) => {}
                        Err(error) => return Err(error),
                    }
                }
                let elapsed = started.elapsed();
                let verifying = self.spec.platform == ServicePlatform::Launchd
                    && verification.extends(&self.spec.paths, elapsed, OPERATION_TIMEOUT);
                if elapsed >= OPERATION_TIMEOUT && !verifying {
                    return Err(ServiceError::Lifecycle(
                        "started daemon did not become ready".into(),
                    ));
                }
                tokio::time::sleep(POLL_INTERVAL).await;
            }
        }
        .await;
        match result {
            Ok(status) => Ok(status),
            // Once the published generation may have migrated its journal,
            // leave the exact starting operation retryable. Systemd can also
            // restart this generation after a failed exec or readiness check.
            Err(error) if keep_enabled => Err(error),
            Err(error) => {
                // Persist the failed activation before disabling restart. If a
                // daemon did start, ordinary lifecycle shutdown must drain it.
                manifest.current.enabled = false;
                manifest.current.inhibited = true;
                manifest.pending = Some("start_failed".into());
                if let Err(rollback) = ownership::save(layout, manifest) {
                    return Err(ServiceError::Degraded(format!(
                        "start failed ({error}); inhibition could not be saved ({rollback})"
                    )));
                }
                let rollback = async {
                    self.disable_manager(layout).await?;
                    self.stop_inner(layout, manifest, false).await?;
                    manifest.current = before;
                    manifest.pending = None;
                    manifest.operation_before = None;
                    ownership::save(layout, manifest)?;
                    if manifest.current.enabled {
                        self.enable_manager(layout, manifest).await?;
                    }
                    Ok::<_, ServiceError>(())
                }
                .await;
                match rollback {
                    Ok(()) => Err(error),
                    Err(rollback) => Err(ServiceError::Degraded(format!(
                        "start failed ({error}); activation rollback incomplete ({rollback})"
                    ))),
                }
            }
        }
    }

    pub(super) async fn stop_inner(
        &self,
        layout: &Layout,
        manifest: &mut Manifest,
        force: bool,
    ) -> ServiceResult<ServiceStatus> {
        self.drain_inner(layout, manifest, StopMode::Normal { force })
            .await
    }

    pub(super) async fn drain_inner(
        &self,
        layout: &Layout,
        manifest: &mut Manifest,
        mode: StopMode,
    ) -> ServiceResult<ServiceStatus> {
        let (force, keep_enabled, instance) = match mode {
            StopMode::Normal { force } => (force, false, None),
            StopMode::Update => (false, true, None),
            StopMode::Drain(id) => (false, true, Some(id)),
        };
        if let Some(instance) = instance
            && (self.spec.platform != ServicePlatform::Systemd
                || force
                || !manifest.current.enabled
                || manifest
                    .shutdown_ticket
                    .as_ref()
                    .is_some_and(|t| t.force || t.instance_id != instance))
        {
            return Err(ServiceError::Ownership(
                "drain identity or policy changed".into(),
            ));
        }
        ownership::check_registration(layout, manifest)?;
        if manifest.pending.as_deref().is_some_and(|pending| {
            !matches!(
                pending,
                "stopping" | "committing_stop" | "restoring_stop" | "start_failed" | "starting"
            )
        }) {
            return Err(ServiceError::Degraded(
                "roll back the pending installation before stopping".into(),
            ));
        }
        let control = self
            .lifecycle
            .as_ref()
            .ok_or_else(|| ServiceError::Lifecycle("lifecycle transport is unavailable".into()))?;
        if let Some(ticket) = manifest.shutdown_ticket.clone()
            && control.receipt(&ticket).await?.is_some_and(|receipt| {
                receipt.ticket == ticket && receipt.phase == ShutdownPhase::Stopped
            })
        {
            if !manifest.current.inhibited || manifest.current.enabled != keep_enabled {
                return Err(ServiceError::Degraded(
                    "stopped receipt has no durable inhibition".into(),
                ));
            }
            return self
                .finish_stop(layout, manifest, &ticket, keep_enabled)
                .await;
        }
        // launchd may still report a failed candidate's PID while its backend
        // exits, before the daemon has ever opened its socket. Recheck both
        // sides so a late-ready daemon still goes through the normal drain.
        let failed_start = manifest.pending.as_deref() == Some("start_failed")
            && manifest.current.inhibited
            && !manifest.current.enabled
            && manifest.shutdown_ticket.is_none();
        let deadline = tokio::time::Instant::now() + OPERATION_TIMEOUT;
        let (live, view) = loop {
            let live = self.live(layout, Some(manifest)).await?;
            let retry = failed_start && tokio::time::Instant::now() < deadline;
            match self.inspect_manager(layout, Some(manifest)).await {
                Ok(view) if retry && live.is_none() && view.state == ManagerState::Running => {}
                Err(ServiceError::ManagerTransition(_)) if retry => {}
                result => break (live, result?),
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        };
        let Some(live) = live else {
            // An offline stop still has to disable the registered job.
            view.check_session(&manifest.current)?;
            if instance.is_some() && manifest.shutdown_ticket.is_some() {
                return Err(drain_receipt_error());
            }
            if manifest.shutdown_ticket.is_some() {
                return Err(ServiceError::Degraded("shutdown outcome lacks its durable stopped receipt; inspect the installation, then roll back offline to recover".into()));
            }
            if instance.is_some() {
                return Err(ServiceError::Degraded(
                    "drain requires the original live daemon or its stopped receipt".into(),
                ));
            }
            if view.state == ManagerState::Running {
                return Err(ServiceError::Degraded(
                    "manager process is live but daemon identity is unavailable".into(),
                ));
            }
            // An ordinary retry may already have finished shutdown. The
            // unit stays enabled even between stopping and publication.
            if keep_enabled {
                check_enabled(&view, manifest)?;
                if manifest.current.inhibited && manifest.pending.is_none() {
                    return self.status_from(layout, manifest).await;
                }
                return Err(ServiceError::Degraded(
                    "the daemon disappeared before the update could stop it".into(),
                ));
            }
            // Own the offline state throughout inhibition and manager unload.
            // A child that passed an earlier check cannot race into admission.
            let _offline = crate::StateGuard::acquire(&self.spec.paths)
                .map_err(|error| ServiceError::Busy(error.to_string()))?;
            manifest.operation_before = Some(manifest.current.clone());
            manifest.current.inhibited = true;
            manifest.current.enabled = false;
            manifest.pending = Some("stopping".into());
            ownership::save(layout, manifest)?;
            self.disable_manager(layout).await?;
            self.unload_manager(layout, manifest).await?;
            manifest.pending = None;
            manifest.operation_before = None;
            ownership::save(layout, manifest)?;
            return self.status_from(layout, manifest).await;
        };
        require_manager_pid(&view, &live.identity)?;
        if let Some(instance) = instance {
            check_enabled(&view, manifest)?;
            if live.identity.instance_id != instance
                || (manifest.shutdown_ticket.is_none() && !live.admission_open)
            {
                return Err(ServiceError::Ownership(
                    "the original daemon is no longer available for drain".into(),
                ));
            }
        }
        let ticket = match &manifest.shutdown_ticket {
            Some(ticket) if ticket.instance_id == live.identity.instance_id => ticket.clone(),
            Some(_) => {
                return Err(ServiceError::Ownership(
                    "pending shutdown belongs to a different daemon incarnation".into(),
                ));
            }
            None => ShutdownTicket::new(&live, force),
        };
        if manifest.shutdown_ticket.is_none() {
            manifest.operation_before = Some(manifest.current.clone());
            manifest.pending = Some("stopping".into());
            manifest.shutdown_ticket = Some(ticket.clone());
            ownership::save(layout, manifest)?;
        }
        let preparation = async {
            let mut status = control.prepare(&ticket).await?;
            let deadline = tokio::time::Instant::now() + OPERATION_TIMEOUT;
            loop {
                let phase = exact_phase(&status, &ticket)?;
                match phase {
                    ShutdownPhase::Prepared | ShutdownPhase::Committed => return Ok(phase),
                    // Only commit happens after durable inhibition. The daemon
                    // permits an exact commit retry when receipt fsync failed.
                    ShutdownPhase::Failed
                        if manifest.pending.as_deref() == Some("committing_stop") =>
                    {
                        return Ok(phase);
                    }
                    ShutdownPhase::Draining => {}
                    ShutdownPhase::Refused if instance.is_some() => {
                        return Err(ServiceError::Busy(
                            "active work prevents the drain. Wait and retry the same approval."
                                .into(),
                        ));
                    }
                    ShutdownPhase::Refused => return Err(ServiceError::Busy(refusal(&status))),
                    _ => {
                        return Err(ServiceError::Lifecycle(
                            "daemon could not prepare shutdown".into(),
                        ));
                    }
                }
                if tokio::time::Instant::now() >= deadline {
                    return Err(ServiceError::Lifecycle(
                        "shutdown preparation timed out".into(),
                    ));
                }
                tokio::time::sleep(POLL_INTERVAL).await;
                status = self.live(layout, Some(manifest)).await?.ok_or_else(|| {
                    ServiceError::Lifecycle("daemon disappeared during shutdown preparation".into())
                })?;
            }
        }
        .await;
        let phase = match preparation {
            Ok(phase) => phase,
            Err(error) => return self.abort_stop(layout, manifest, &ticket, error).await,
        };
        if phase == ShutdownPhase::Prepared {
            manifest.current.inhibited = true;
            manifest.current.enabled = keep_enabled;
            if let Err(error) = ownership::save(layout, manifest) {
                return self.abort_stop(layout, manifest, &ticket, error).await;
            }
            if !keep_enabled && let Err(error) = self.disable_manager(layout).await {
                return self.abort_stop(layout, manifest, &ticket, error).await;
            }
            manifest.pending = Some("committing_stop".into());
            if let Err(error) = ownership::save(layout, manifest) {
                return self.abort_stop(layout, manifest, &ticket, error).await;
            }
        } else if !manifest.current.inhibited
            || manifest.current.enabled != keep_enabled
            || manifest.pending.as_deref() != Some("committing_stop")
        {
            return Err(ServiceError::Degraded(
                "committed shutdown has no durable inhibition".into(),
            ));
        }
        // Commit may be applied even when its reply is lost. Never abort or
        // unload based on EOF; only the exact stopped receipt permits cleanup.
        let commit = control.commit(&ticket).await;
        if let Ok(status) = &commit
            && !matches!(
                exact_phase(status, &ticket)?,
                ShutdownPhase::Committed | ShutdownPhase::Stopped
            )
        {
            if instance.is_some() {
                return Err(drain_receipt_error());
            }
            return Err(ServiceError::Degraded(
                "shutdown commit was not acknowledged; retry stop with the same stored ticket"
                    .into(),
            ));
        }
        let deadline = tokio::time::Instant::now() + OPERATION_TIMEOUT;
        loop {
            if control.receipt(&ticket).await?.is_some_and(|receipt| {
                receipt.ticket == ticket && receipt.phase == ShutdownPhase::Stopped
            }) {
                return self
                    .finish_stop(layout, manifest, &ticket, keep_enabled)
                    .await;
            }
            if tokio::time::Instant::now() >= deadline {
                if instance.is_some() {
                    return Err(drain_receipt_error());
                }
                if keep_enabled {
                    return Err(ServiceError::Degraded(
                        "the update could not confirm shutdown. Check `quip daemon status` before retrying. If the GPU driver is stuck, save your work and reboot.".into(),
                    ));
                }
                return Err(ServiceError::Degraded(format!(
                    "shutdown stopped receipt not observed; retry stop to recover{}",
                    if commit.is_err() {
                        " after lost commit reply"
                    } else {
                        ""
                    }
                )));
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    async fn abort_stop(
        &self,
        layout: &Layout,
        manifest: &mut Manifest,
        ticket: &ShutdownTicket,
        error: ServiceError,
    ) -> ServiceResult<ServiceStatus> {
        let control = self.lifecycle.as_ref().expect("stop checked transport");
        let result = async {
            let status = control.abort(ticket).await?;
            if exact_phase(&status, ticket)? != ShutdownPhase::Aborted || !status.admission_open {
                return Err(ServiceError::Lifecycle(
                    "daemon did not reopen admission after abort".into(),
                ));
            }
            let before = manifest.operation_before.clone().ok_or_else(|| {
                ServiceError::Degraded("missing pre-shutdown service flags".into())
            })?;
            let restore_manager = manifest.pending.as_deref() == Some("restoring_stop")
                || manifest.current.enabled != before.enabled;
            manifest.current = before;
            if restore_manager {
                // If restoring the manager flags fails or the controller exits,
                // another stop invocation uses this same abort and flags.
                manifest.pending = Some("restoring_stop".into());
                ownership::save(layout, manifest)?;
                if manifest.current.enabled {
                    self.enable_manager(layout, manifest).await?;
                } else {
                    self.disable_manager(layout).await?;
                }
            }
            manifest.shutdown_ticket = None;
            manifest.pending = None;
            manifest.operation_before = None;
            ownership::save(layout, manifest)?;
            Ok::<_, ServiceError>(())
        }
        .await;
        match result {
            Ok(()) => Err(error),
            Err(abort) => Err(ServiceError::Degraded(format!(
                "stop failed ({error}); abort or restart-policy restoration failed ({abort}); admission or manager state requires inspection"
            ))),
        }
    }

    async fn finish_stop(
        &self,
        layout: &Layout,
        manifest: &mut Manifest,
        ticket: &ShutdownTicket,
        keep_enabled: bool,
    ) -> ServiceResult<ServiceStatus> {
        let deadline = tokio::time::Instant::now() + OPERATION_TIMEOUT;
        let _offline = loop {
            if let Some(live) = self.live(layout, Some(manifest)).await?
                && live.identity.instance_id != ticket.instance_id
            {
                return Err(ServiceError::Ownership(
                    "a replacement daemon appeared before service unload".into(),
                ));
            }
            match crate::StateGuard::acquire(&self.spec.paths) {
                Ok(guard) => break guard,
                Err(error) if tokio::time::Instant::now() >= deadline => {
                    return Err(ServiceError::Busy(format!(
                        "stopped daemon has not released state ownership: {error}"
                    )));
                }
                Err(_) => tokio::time::sleep(POLL_INTERVAL).await,
            }
        };
        manifest.current.inhibited = true;
        manifest.current.enabled = keep_enabled;
        ownership::save(layout, manifest)?;
        if !keep_enabled {
            self.disable_manager(layout).await?;
        }
        // launchd/systemd can retain the exited PID briefly after state release.
        loop {
            match self.inspect_manager(layout, Some(manifest)).await {
                Ok(view) if view.state != ManagerState::Running => {
                    if keep_enabled {
                        check_enabled(&view, manifest)?;
                    }
                    break;
                }
                Ok(_) | Err(ServiceError::ManagerTransition(_)) => {}
                Err(error) => return Err(error),
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(ServiceError::Degraded(
                    "manager still reports a process after daemon stopped".into(),
                ));
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
        if !keep_enabled {
            self.unload_manager(layout, manifest).await?;
        }
        manifest.shutdown_ticket = None;
        manifest.pending = None;
        manifest.operation_before = None;
        ownership::save(layout, manifest)?;
        self.status_from(layout, manifest).await
    }
}

fn drain_receipt_error() -> ServiceError {
    ServiceError::Degraded(
        "drain lacks a verified stopped receipt. Preserve the ticket and checkpoint. Retry --install-drained only with the same approval and proof after checking the original service. If the receipt stays missing, stop for incident review.".into(),
    )
}

pub(super) fn check_enabled(view: &manager::ManagerView, manifest: &Manifest) -> ServiceResult<()> {
    if manifest.identity.platform != ServicePlatform::Systemd || view.enabled != Some(true) {
        return Err(ServiceError::Ownership(
            "the owned systemd unit must remain enabled".into(),
        ));
    }
    view.check_activation(ServicePlatform::Systemd, &manifest.current)
}

/// The message for a refused ordinary stop, naming a turn that waits for the
/// GPU when the daemon reports one: that turn does not end on its own.
fn refusal(status: &LifecycleStatus) -> String {
    let reason = status
        .operation
        .as_ref()
        .and_then(|operation| operation.reason.as_deref());
    match reason {
        Some(
            reason @ (crate::lifecycle::TEMPORARY_REFUSAL
            | crate::lifecycle::JOB_REFUSAL
            | crate::lifecycle::ENGINE_REFUSAL),
        ) => reason.to_owned(),
        Some(reason) if reason.starts_with(crate::lifecycle::GPU_WAIT_REFUSAL) => format!(
            "active work prevents ordinary stop; {reason} Cancel that turn, or use --force to \
             pause it."
        ),
        _ => "active work prevents ordinary stop; use --force to pause it".into(),
    }
}

fn exact_phase(status: &LifecycleStatus, ticket: &ShutdownTicket) -> ServiceResult<ShutdownPhase> {
    status
        .operation
        .as_ref()
        .filter(|operation| {
            operation.ticket == *ticket && status.identity.instance_id == ticket.instance_id
        })
        .map(|operation| operation.phase)
        .ok_or_else(|| {
            ServiceError::Ownership(
                "lifecycle response belongs to another shutdown operation".into(),
            )
        })
}
