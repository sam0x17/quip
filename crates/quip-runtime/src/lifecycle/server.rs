use super::persist_receipt;
use crate::{
    Result, RuntimeError,
    engine::{EngineShutdownPermit, ManagedEngine},
    execution::{Supervisor, protocol},
    journal::JournalHandle,
    settings::LiveSettings,
};
use quip_types::*;
use std::sync::{Arc, Mutex};
use tokio::sync::{Notify, oneshot};

#[derive(Clone)]
pub(crate) struct Admission(Arc<AdmissionInner>);

struct AdmissionInner {
    state: Mutex<(bool, usize)>,
    changed: Notify,
}

pub(crate) struct Activity(Admission);

impl Admission {
    pub fn new() -> Self {
        Self(Arc::new(AdmissionInner {
            state: Mutex::new((true, 0)),
            changed: Notify::new(),
        }))
    }

    pub fn enter(&self) -> std::result::Result<Activity, ProtocolError> {
        let mut state = self.0.state.lock().expect("admission mutex poisoned");
        if !state.0 {
            return Err(protocol(ErrorCode::Busy, SHUTDOWN_ADMISSION_CLOSED));
        }
        state.1 += 1;
        Ok(Activity(self.clone()))
    }

    pub fn is_open(&self) -> bool {
        self.0.state.lock().expect("admission mutex poisoned").0
    }
    pub fn pending(&self) -> usize {
        self.0.state.lock().expect("admission mutex poisoned").1
    }
    pub fn set_open(&self, open: bool) {
        self.0.state.lock().expect("admission mutex poisoned").0 = open;
    }
    pub async fn changed(&self) {
        self.0.changed.notified().await;
    }
}

impl Drop for Activity {
    fn drop(&mut self) {
        let mut state = self.0.0.state.lock().expect("admission mutex poisoned");
        state.1 -= 1;
        self.0.0.changed.notify_one();
    }
}

pub(crate) struct LifecycleControl {
    pub command: LifecycleCommand,
    pub reply: oneshot::Sender<std::result::Result<ServerResult, ProtocolError>>,
    pub written: oneshot::Receiver<()>,
}

pub(crate) struct Lifecycle {
    status: LifecycleStatus,
    /// Reported by inspections, which read it on a blocking thread. Absent
    /// when the daemon has no settings baseline.
    pub settings: Option<Arc<LiveSettings>>,
    pub admission: Admission,
    pub ephemeral_chats: crate::ephemeral::EphemeralChats,
    pauses_recorded: bool,
    commit_attempted: bool,
    engine_shutdown: Option<EngineShutdownPermit>,
    #[cfg(test)]
    receipt_writer: fn(&DaemonIdentity, &ShutdownOperation) -> Result<()>,
}

impl Lifecycle {
    pub fn new(identity: DaemonIdentity) -> Self {
        Self {
            status: LifecycleStatus {
                identity,
                generation: 0,
                admission_open: true,
                operation: None,
                settings: None,
                goals_paused_at_startup: 0,
                update_busy: false,
            },
            settings: None,
            admission: Admission::new(),
            ephemeral_chats: Default::default(),
            pauses_recorded: false,
            commit_attempted: false,
            engine_shutdown: None,
            #[cfg(test)]
            receipt_writer: persist_receipt,
        }
    }

    pub fn status(&self) -> LifecycleStatus {
        let mut status = self.status.clone();
        status.admission_open = self.admission.is_open();
        status
    }

    // Sample in-memory work only. Prepare still fences admission and
    // checks the journal and engine. Leave closed admission to recovery.
    fn inspection(
        &self,
        supervisor: Option<&Supervisor>,
        engine_changing: bool,
    ) -> LifecycleStatus {
        let mut status = self.status();
        status.update_busy = status.admission_open
            && self.blocks_update(
                supervisor.is_some_and(Supervisor::blocks_update),
                engine_changing,
            );
        status
    }

    pub(crate) fn blocks_update(&self, owned: bool, engine_changing: bool) -> bool {
        owned
            || engine_changing
            || self.admission.pending() != 0
            || self.ephemeral_chats.blocks_update()
    }

    fn transition(&mut self, phase: ShutdownPhase, reason: Option<String>) -> Result<()> {
        let mut operation = self
            .status
            .operation
            .clone()
            .expect("shutdown operation exists");
        operation.phase = phase;
        operation.reason = reason;
        #[cfg(test)]
        let persist_receipt = self.receipt_writer;
        if let Err(error) = persist_receipt(&self.status.identity, &operation) {
            operation.phase = ShutdownPhase::Failed;
            operation.reason = Some(if self.commit_attempted {
                format!("commit persistence is uncertain; retry the same commit ticket: {error}")
            } else {
                error.to_string()
            });
            self.status.operation = Some(operation);
            self.admission.set_open(false);
            return Err(error);
        }
        self.status.operation = Some(operation);
        Ok(())
    }

    fn validate_ticket(&self, ticket: &ShutdownTicket) -> std::result::Result<(), ProtocolError> {
        if ticket.instance_id != self.status.identity.instance_id {
            return Err(protocol(
                ErrorCode::Conflict,
                "shutdown ticket belongs to another daemon incarnation",
            ));
        }
        Ok(())
    }

    // The updater publishes this marker before asking the daemon to drain.
    // If its state cannot be read, preserve work until the next attempt.
    fn updating(&self) -> bool {
        self.status
            .identity
            .config_dir
            .join("service/update.json")
            .try_exists()
            .unwrap_or(true)
    }

    /// Only an explicit stop or a forced drain may cancel a running
    /// engine transition. An Abort after a refused update must be harmless.
    pub fn can_preempt(&self, command: &LifecycleCommand) -> bool {
        matches!(command, LifecycleCommand::Prepare { ticket }
            if ticket.instance_id == self.status.identity.instance_id
                && ticket.generation == self.status.generation
                && self.admission.is_open()
                && (ticket.force || !self.updating()))
    }

    fn refuse(&mut self, reason: String) {
        if self
            .transition(ShutdownPhase::Refused, Some(reason))
            .is_ok()
        {
            self.admission.set_open(true);
        }
    }

    pub async fn handle(
        &mut self,
        control: LifecycleControl,
        journal: &JournalHandle,
        supervisor: Option<&Supervisor>,
        engine: Option<&mut ManagedEngine>,
        engine_changing: bool,
    ) -> Option<oneshot::Receiver<()>> {
        // Startup recovery finishes before the daemon takes a command, so
        // every reply reports the goals it paused.
        if let Some(supervisor) = supervisor {
            self.status.goals_paused_at_startup = supervisor.goals_paused_at_startup();
        }
        // Reading the settings file can take a parse, so it happens off the
        // daemon loop, and the reply follows when it is done.
        if let (LifecycleCommand::Inspect, Some(live)) = (&control.command, &self.settings) {
            let mut status = self.inspection(supervisor, engine_changing);
            let live = Arc::clone(live);
            tokio::spawn(async move {
                let response = match tokio::task::spawn_blocking(move || live.status()).await {
                    Ok(settings) => {
                        status.settings = Some(settings);
                        Ok(ServerResult::Lifecycle(status))
                    }
                    Err(_) => Err(protocol(
                        ErrorCode::Internal,
                        "the settings inspection stopped",
                    )),
                };
                let _ = control.reply.send(response);
            });
            return None;
        }
        let commit = matches!(&control.command, LifecycleCommand::Commit { .. });
        let response = self
            .command(
                control.command,
                journal,
                supervisor,
                engine,
                engine_changing,
            )
            .await;
        let committed = commit
            && response.as_ref().is_ok_and(|status| {
                status
                    .operation
                    .as_ref()
                    .is_some_and(|operation| operation.phase == ShutdownPhase::Committed)
            });
        let _ = control.reply.send(response.map(ServerResult::Lifecycle));
        committed.then_some(control.written)
    }

    async fn command(
        &mut self,
        command: LifecycleCommand,
        journal: &JournalHandle,
        supervisor: Option<&Supervisor>,
        engine: Option<&mut ManagedEngine>,
        engine_changing: bool,
    ) -> std::result::Result<LifecycleStatus, ProtocolError> {
        let ticket = match &command {
            // `handle` adds the live settings.
            LifecycleCommand::Inspect => return Ok(self.inspection(supervisor, engine_changing)),
            LifecycleCommand::Prepare { ticket }
            | LifecycleCommand::Commit { ticket }
            | LifecycleCommand::Abort { ticket } => ticket,
        };
        self.validate_ticket(ticket)?;
        let same = self
            .status
            .operation
            .as_ref()
            .is_some_and(|operation| operation.ticket == *ticket);
        match command {
            LifecycleCommand::Inspect => unreachable!(),
            LifecycleCommand::Prepare { ticket } => {
                if same {
                    return Ok(self.status());
                }
                if !self.admission.is_open() || ticket.generation != self.status.generation {
                    return Err(protocol(
                        ErrorCode::Conflict,
                        "shutdown preparation is stale or another operation owns admission",
                    ));
                }
                self.status.generation =
                    self.status.generation.checked_add(1).ok_or_else(|| {
                        protocol(ErrorCode::Internal, "shutdown generation exhausted")
                    })?;
                self.admission.set_open(false);
                self.pauses_recorded = false;
                let force = ticket.force;
                self.status.operation = Some(ShutdownOperation {
                    ticket,
                    phase: ShutdownPhase::Draining,
                    reason: None,
                });
                if self.transition(ShutdownPhase::Draining, None).is_err() {
                    return Ok(self.status());
                }
                // A service update leaves the probe or swap running. Give
                // the controller its normal refusal and matching abort.
                if !force && engine_changing {
                    self.refuse(ENGINE_REFUSAL.into());
                    return Ok(self.status());
                }
                if !force {
                    // Check admission first. A chat finishing its open can
                    // move from a pending permit into the live chat table.
                    let pending = self.admission.pending() != 0
                        || supervisor.is_some_and(Supervisor::has_owners);
                    let temporary = self.ephemeral_chats.blocks_update() && self.updating();
                    match journal
                        .call(|store| {
                            // A job can outlive its turn. Service managers may stop the
                            // whole process tree when replacing an idle daemon.
                            let runs = !store.list_executing_runs(None, 1)?.is_empty();
                            Ok((runs, store.has_running_jobs()?))
                        })
                        .await
                    {
                        Ok((runs, jobs)) if pending || runs || jobs || temporary => {
                            let reason = if jobs {
                                JOB_REFUSAL.to_owned()
                            } else if temporary {
                                TEMPORARY_REFUSAL.to_owned()
                            } else {
                                let wait = engine.as_deref().and_then(ManagedEngine::gpu_wait);
                                active_work(wait.as_deref())
                            };
                            self.refuse(reason);
                        }
                        Ok(_) => {
                            let engine_result = match engine {
                                Some(engine) => tokio::time::timeout(
                                    std::time::Duration::from_secs(2),
                                    engine.prepare_stop(),
                                )
                                .await
                                .map_err(|_| {
                                    "could not establish idle backend activity in time".to_owned()
                                })
                                .and_then(|result| {
                                    result.map(Some).map_err(|error| error.to_string())
                                }),
                                None => Ok(None),
                            };
                            match engine_result {
                                Ok(permit) => {
                                    self.engine_shutdown = permit;
                                    let _ = self.transition(ShutdownPhase::Prepared, None);
                                }
                                Err(reason) => self.refuse(reason),
                            }
                        }
                        Err(error) => {
                            let _ = self.transition(ShutdownPhase::Failed, Some(error.to_string()));
                        }
                    }
                }
            }
            LifecycleCommand::Commit { .. } => {
                if !same {
                    return Err(protocol(
                        ErrorCode::Conflict,
                        "shutdown commit does not own admission",
                    ));
                }
                match self
                    .status
                    .operation
                    .as_ref()
                    .expect("matching operation")
                    .phase
                {
                    ShutdownPhase::Committed => {}
                    ShutdownPhase::Prepared => {
                        self.commit_attempted = true;
                        let _ = self.transition(ShutdownPhase::Committed, None);
                    }
                    ShutdownPhase::Failed if self.commit_attempted => {
                        let _ = self.transition(ShutdownPhase::Committed, None);
                    }
                    _ => {
                        return Err(protocol(
                            ErrorCode::Conflict,
                            "shutdown must be prepared before commit",
                        ));
                    }
                }
            }
            LifecycleCommand::Abort { .. } => {
                if !same {
                    return Err(protocol(
                        ErrorCode::Conflict,
                        "shutdown abort does not own admission",
                    ));
                }
                if self.commit_attempted
                    || matches!(
                        self.status
                            .operation
                            .as_ref()
                            .expect("matching operation")
                            .phase,
                        ShutdownPhase::Committed | ShutdownPhase::Stopped
                    )
                {
                    return Err(protocol(
                        ErrorCode::Conflict,
                        "committed shutdown cannot be aborted",
                    ));
                }
                // A controller aborts a refused preparation to release its
                // ticket. Keep that refusal in the receipt across repeated
                // aborts so the last busy check remains diagnosable.
                let reason = self
                    .status
                    .operation
                    .as_ref()
                    .filter(|op| {
                        matches!(op.phase, ShutdownPhase::Refused | ShutdownPhase::Aborted)
                    })
                    .and_then(|op| op.reason.clone());
                if self.transition(ShutdownPhase::Aborted, reason).is_ok() {
                    self.engine_shutdown = None;
                    self.admission.set_open(true);
                }
            }
        }
        Ok(self.status())
    }

    pub fn take_engine_shutdown(&mut self) -> Option<EngineShutdownPermit> {
        self.engine_shutdown.take()
    }

    pub async fn advance(&mut self, journal: &JournalHandle, supervisor: Option<&Supervisor>) {
        if self.admission.pending() != 0
            || !self.status.operation.as_ref().is_some_and(|operation| {
                operation.phase == ShutdownPhase::Draining && operation.ticket.force
            })
        {
            return;
        }
        if !self.pauses_recorded {
            // The single journal closure snapshots and persists every intent before
            // cancellation, without interleaving executor state transitions.
            let result = journal
                .call(|store| {
                    let mut after = None;
                    loop {
                        let runs = store.list_executing_runs(after, 256)?;
                        if runs.is_empty() {
                            break;
                        }
                        for run in &runs {
                            store.execute(
                                &CommandRequest::new(Command::RequestRunStopPause {
                                    lease: run.lease(),
                                }),
                                crate::now_ms(),
                            )?;
                        }
                        after = runs.last().map(|run| run.id);
                    }
                    Ok(())
                })
                .await;
            if let Err(error) = result {
                let _ = self.transition(ShutdownPhase::Failed, Some(error.to_string()));
                return;
            }
            self.pauses_recorded = true;
            if let Some(supervisor) = supervisor {
                supervisor.cancel_all();
            }
        }
        if supervisor.is_some_and(Supervisor::has_owners) {
            return;
        }
        // Bare journal servers may have externally created runs without actors.
        // Only settle these after every tracked executor has completed cleanup.
        let result = journal
            .call(|store| {
                loop {
                    let runs = store.list_executing_runs(None, 256)?;
                    if runs.is_empty() {
                        break;
                    }
                    for run in runs {
                        store.execute(
                            &CommandRequest::new(Command::SetRunState {
                                lease: run.lease(),
                                state: RunState::Paused,
                                reason: Some("user_requested_stop".into()),
                            }),
                            crate::now_ms(),
                        )?;
                    }
                }
                Ok(())
            })
            .await;
        match result {
            Ok(()) => {
                let _ = self.transition(ShutdownPhase::Prepared, None);
            }
            Err(error) => {
                let _ = self.transition(ShutdownPhase::Failed, Some(error.to_string()));
            }
        }
    }

    pub fn stopped(&mut self) -> Result<()> {
        if self
            .status
            .operation
            .as_ref()
            .is_some_and(|operation| operation.phase == ShutdownPhase::Committed)
        {
            self.transition(ShutdownPhase::Stopped, None)?;
        }
        Ok(())
    }

    pub fn failed(&mut self, error: &RuntimeError) {
        if self.status.operation.is_some() {
            let _ = self.transition(ShutdownPhase::Failed, Some(error.to_string()));
        }
    }
}

/// Keep the refusal independent of any chat title or other private detail.
pub(crate) const ENGINE_REFUSAL: &str =
    "Waiting for the engine transition to finish before updating Quip.";
pub(crate) const TEMPORARY_REFUSAL: &str =
    "An unsaved or temporary chat is open. Finish or close it before updating Quip.";

/// The service relays this exact refusal, including the risk of forcing a stop.
pub(crate) const JOB_REFUSAL: &str = "background jobs are running. Wait for them to finish or check /jobs. Using --force can interrupt them.";

/// Starts the reason for a refused ordinary stop while a turn waits for the
/// GPU, so the service can tell the user how to end the wait.
pub(crate) const GPU_WAIT_REFUSAL: &str = "a turn is waiting for the GPU: ";

/// Why an ordinary stop is refused while work is active. A turn waiting for
/// the GPU does not end while another process holds the memory, so the reason
/// names the wait.
fn active_work(gpu_wait: Option<&str>) -> String {
    match gpu_wait {
        Some(wait) => format!("{GPU_WAIT_REFUSAL}{wait}"),
        None => "active or queued work prevents ordinary stop; use force to pause it".into(),
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
