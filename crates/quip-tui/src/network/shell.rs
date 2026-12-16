//! Recover shell receipts by inspecting the original command ID after a lost response.
use super::*;

use tokio_util::task::AbortOnDropHandle;

/// A running receipt can precede a long or failed bind, even a trust
/// question. Keep the unbound receipt socket available for Escape until
/// the shell poller owns the exact accepted request.
pub(super) struct FirstShell {
    pub(super) record: Box<UserShellRecord>,
    cancel: CancellationToken,
    watch: Option<AbortOnDropHandle<Box<UserShellRecord>>>,
}

impl FirstShell {
    pub(super) fn settled(record: Box<UserShellRecord>) -> Self {
        Self {
            record,
            cancel: CancellationToken::new(),
            watch: None,
        }
    }

    pub(super) fn accepted(
        paths: &RuntimePaths,
        client: Client,
        first: Box<FirstTurnRequest<UserShellRequest>>,
        record: Box<UserShellRecord>,
        cancel: CancellationToken,
    ) -> Self {
        if record.status != UserShellStatus::Running {
            return Self::settled(record);
        }
        let paths = paths.clone();
        let signal = cancel.clone();
        let watch = tokio::spawn(async move {
            signal.cancelled().await;
            let mut client = Some(client);
            loop {
                let connection = match client.take() {
                    Some(client) => Ok(client),
                    None => connect(&paths).await,
                };
                if let Ok(mut socket) = connection
                    && let Ok(ServerResult::UserShell(Some(record))) =
                        exchange(&mut socket, ClientAction::CancelFirstShell(first.clone())).await
                    && record.request == first.turn
                {
                    return record;
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        });
        Self {
            record,
            cancel,
            watch: Some(AbortOnDropHandle::new(watch)),
        }
    }

    async fn bound(self) -> (Box<UserShellRecord>, CancellationToken) {
        // A confirmed stop needs only inspection. If the unbound socket
        // failed, transfer the still-requested stop to the saved poller.
        if self.cancel.is_cancelled()
            && let Some(watch) = self.watch
            && let Ok(Ok(record)) = tokio::time::timeout(REQUEST_TIMEOUT, watch).await
        {
            return (record, CancellationToken::new());
        }
        (self.record, self.cancel)
    }
}

pub(super) struct Job {
    request: UserShellRequest,
    cancel: CancellationToken,
    awaiting_start: bool,
    last: Option<Box<UserShellRecord>>,
}

impl Worker {
    fn shell_scope(&self) -> Option<UserShellScope> {
        let session = self.attached.as_ref()?;
        Some(UserShellScope {
            session_id: session.id,
            branch_id: session.active_branch,
        })
    }

    pub(super) async fn start_shell(&mut self, request: UserShellRequest) -> Result<(), TuiError> {
        if self.pending_attach.is_some() || Some(request.scope()) != self.shell_scope() {
            self.emit(Update::ShellProblem {
                request,
                message: "The active chat changed before shell submission.".into(),
            })
            .await;
            return Ok(());
        }
        if self
            .shell
            .as_ref()
            .is_some_and(|job| job.request.scope() == request.scope())
        {
            // A branch refresh can display the journaled result before our next poll.
            // Read the outstanding receipt before deciding this submission is busy.
            self.poll_shell().await?;
            if self.shell.is_some() {
                self.emit(Update::ShellProblem {
                    request,
                    message: "A bash command is already running. Press esc to cancel it first."
                        .into(),
                })
                .await;
                return Ok(());
            }
        }
        self.shell = Some(Job {
            request: request.clone(),
            awaiting_start: true,
            cancel: CancellationToken::new(),
            last: None,
        });
        self.request_shell(UserShellAction::Start(request)).await
    }

    /// The saved chat and this exact job already have a receipt. In
    /// particular, a reconnect must never issue a second standalone start.
    pub(super) async fn accept_first_shell(&mut self, first: FirstShell) -> Result<(), TuiError> {
        let (record, cancel) = first.bound().await;
        if Some(record.request.scope()) != self.shell_scope() {
            // Another client switched branches. Settle the provisional
            // card without monitoring or cancelling the new branch's job.
            self.emit(Update::Shell(record)).await;
            return Ok(());
        }
        self.shell = Some(Job {
            request: record.request.clone(),
            awaiting_start: false,
            cancel,
            last: None,
        });
        self.report_shell(record, false).await;
        if self
            .shell
            .as_ref()
            .is_some_and(|job| job.cancel.is_cancelled())
        {
            self.poll_shell().await?;
        }
        Ok(())
    }

    pub(super) async fn cancel_shell(
        &mut self,
        scope: UserShellScope,
        id: CommandId,
    ) -> Result<(), TuiError> {
        if Some(scope) == self.shell_scope()
            && let Some(job) = &mut self.shell
            && job.request.scope() == scope
            && job.request.id == id
        {
            job.cancel.cancel();
            self.request_shell(UserShellAction::Cancel { scope, id })
                .await?;
        }
        Ok(())
    }

    pub(super) async fn poll_shell(&mut self) -> Result<(), TuiError> {
        if self.fresh.shell.is_some()
            || matches!(
                self.pending.as_ref().map(|pending| &pending.action),
                Some(ClientAction::StartFirstShell(_) | ClientAction::CancelFirstShell(_))
            )
        {
            return Ok(());
        }
        let Some(scope) = self.shell_scope() else {
            return Ok(());
        };
        let action = match &self.shell {
            Some(job) if job.request.scope() == scope => {
                let id = job.request.id;
                if job.cancel.is_cancelled() {
                    UserShellAction::Cancel { scope, id }
                } else if job.awaiting_start {
                    // Start is idempotent with this exact request, including its command ID.
                    UserShellAction::Start(job.request.clone())
                } else {
                    UserShellAction::Inspect { scope, id }
                }
            }
            _ => {
                self.shell = None;
                UserShellAction::Active(scope)
            }
        };
        self.request_shell(action).await
    }

    async fn request_shell(&mut self, action: UserShellAction) -> Result<(), TuiError> {
        let scope = action.scope();
        let discovering = matches!(action, UserShellAction::Active(_));
        let cancelling = matches!(action, UserShellAction::Cancel { .. });
        let starting = matches!(action, UserShellAction::Start(_));
        let reply = self.ask(ClientAction::UserShell(Box::new(action))).await;
        let record = match reply {
            Ok(ServerResult::UserShell(Some(record)))
                if record.request.scope() == scope
                    && self
                        .shell
                        .as_ref()
                        .is_none_or(|job| job.request == record.request) =>
            {
                record
            }
            Ok(ServerResult::UserShell(None)) if discovering => return Ok(()),
            Ok(ServerResult::UserShell(None)) => {
                self.shell_problem("The daemon has no receipt for this shell command. Check its effects before running it again.".into()).await;
                return Ok(());
            }
            // A daemon that drains to stop, as for an update, ran nothing:
            // the command ends with what the service is doing.
            Err(error)
                if starting
                    && matches!(error, TuiError::Runtime(RuntimeError::Remote(_)))
                    && self.is_outage(&error) =>
            {
                let message = self.away(&error).await.unwrap_or_default();
                self.shell_problem(message).await;
                return Ok(());
            }
            // A complete Busy response leaves the anonymous owner socket
            // usable. Keep the job and retry this poll on the next tick.
            Err(TuiError::Runtime(RuntimeError::Remote(error)))
                if self.anonymous.is_some() && !starting && error.code == ErrorCode::Busy =>
            {
                return Ok(());
            }
            Err(TuiError::Runtime(RuntimeError::Remote(error)))
                if starting || error.code != ErrorCode::Busy =>
            {
                if starting
                    && !self.paths.is_remote()
                    && let Some(job) = &self.shell
                    && let Some(question) = super::directory::refused_question(
                        &error,
                        self.private_scope.is_some(),
                        Refused::Shell(job.request.clone()),
                    )
                {
                    self.shell = None;
                    self.emit(Update::DirectoryMissing(Box::new(question)))
                        .await;
                    return Ok(());
                }
                if !discovering {
                    let message = super::environment::unavailable(&error)
                        .unwrap_or_else(|| error.to_string());
                    self.shell_problem(message).await;
                }
                return Ok(());
            }
            Ok(_) | Err(_) => {
                self.client = None;
                if !discovering {
                    if let Some(job) = &mut self.shell {
                        job.last = None;
                    }
                    self.emit(Update::Status(
                        "Reconnecting to the shell command...".into(),
                    ))
                    .await;
                }
                return Ok(());
            }
        };
        self.report_shell(record, cancelling).await;
        Ok(())
    }

    async fn report_shell(&mut self, record: Box<UserShellRecord>, cancelling: bool) {
        let finished = record.status != UserShellStatus::Running;
        let job = self.shell.get_or_insert_with(|| Job {
            request: record.request.clone(),
            awaiting_start: false,
            cancel: CancellationToken::new(),
            last: None,
        });
        // An inspect reply must not acknowledge Escape pressed in flight.
        if cancelling {
            job.cancel = CancellationToken::new();
        }
        job.awaiting_start = false;
        if job.last.as_ref() != Some(&record) {
            job.last = Some(record.clone());
            self.emit(Update::Shell(record)).await;
        }
        if finished {
            self.shell = None;
        }
    }

    async fn shell_problem(&mut self, message: String) {
        if let Some(job) = self.shell.take() {
            self.emit(Update::ShellProblem {
                request: job.request,
                message,
            })
            .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{fixture, quiet_trust, read_request, reply};
    use super::*;
    use tokio::io::BufReader;

    #[tokio::test]
    async fn first_shell_cancel_survives_an_unavailable_binding_and_a_lost_cancel_reply() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let (_dir, paths, listener) = fixture();
            let draft = SessionId::new();
            let ServerResult::ProjectTrust(view) = quiet_trust(draft) else {
                unreachable!()
            };
            let turn = UserShellRequest {
                id: CommandId::new(),
                session_id: SessionId::new(),
                branch_id: BranchId::new(),
                command: "echo first".into(),
                exclude_from_context: true,
            };
            let first = Box::new(FirstTurnRequest {
                draft,
                creation: CommandId::new(),
                create: Command::CreateSession {
                    id: turn.session_id,
                    branch_id: turn.branch_id,
                    parent_id: None,
                    cwd: "/".into(),
                    name: "chat".into(),
                    environment: Some(EnvironmentId::new()),
                    tools: None,
                },
                preferences: Default::default(),
                trust: FirstTurnTrust::from(view.as_ref()),
                turn: turn.clone(),
            });
            let record = Box::new(UserShellRecord {
                request: turn,
                status: UserShellStatus::Running,
                output: String::new(),
                truncated: false,
                artifact: None,
                output_offset: 0,
                printed_bytes: None,
                output_raw_end: None,
            });
            let client = connect(&paths).await.unwrap();
            let cancel = CancellationToken::new();
            let pending = FirstShell::accepted(&paths, client, first.clone(), record.clone(), cancel.clone());
            // Leave the saved chat unbound until both attempts reach the
            // daemon. No worker tick or successful read is required.
            cancel.cancel();
            for lost in [true, false] {
                let mut stream = BufReader::new(listener.accept().await.unwrap().0);
                let request = read_request(&mut stream).await;
                assert!(matches!(&request.action, ClientAction::CancelFirstShell(actual) if actual == &first));
                if !lost {
                    reply(&mut stream, &request, ServerResult::UserShell(Some(record.clone()))).await;
                }
            }
            let (accepted, signal) = pending.bound().await;
            assert_eq!(accepted, record);
            assert!(!signal.is_cancelled());
        }).await.unwrap();
    }
}
