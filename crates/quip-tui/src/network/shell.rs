//! Recover shell receipts by inspecting the original command ID after a lost response.
use super::*;

pub(super) struct Job {
    request: UserShellRequest,
    cancel: bool,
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
            cancel: false,
            last: None,
        });
        self.request_shell(UserShellAction::Start(request)).await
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
            job.cancel = true;
            self.request_shell(UserShellAction::Cancel { scope, id })
                .await?;
        }
        Ok(())
    }

    pub(super) async fn poll_shell(&mut self) -> Result<(), TuiError> {
        let Some(scope) = self.shell_scope() else {
            return Ok(());
        };
        let action = match &self.shell {
            Some(job) if job.request.scope() == scope => {
                let id = job.request.id;
                if job.cancel {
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
        let finished = record.status != UserShellStatus::Running;
        let job = self.shell.get_or_insert_with(|| Job {
            request: record.request.clone(),
            awaiting_start: false,
            cancel: false,
            last: None,
        });
        job.cancel = false;
        job.awaiting_start = false;
        if job.last.as_ref() != Some(&record) {
            job.last = Some(record.clone());
            self.emit(Update::Shell(record)).await;
        }
        if finished {
            self.shell = None;
        }
        Ok(())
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
