//! Checks the daemon makes before a command that binds an environment
//! snapshot or a working directory reaches the journal, and what a changed
//! binding lets run again. Snapshot values are read only to check that a
//! snapshot loads and that its `SHELL` is usable; they never reach a reply.

use crate::{
    EnvironmentStore,
    execution::{Supervisor, agents::PAGE, goals, protocol, store_error},
    journal::JournalHandle,
};
use quip_store::{BindingProblem, StoreError};
use quip_types::*;
use std::path::{Path, PathBuf};

/// A fork into a chosen directory or snapshot must name an existing directory
/// by its canonical path and a private snapshot file of this user, and a new
/// chat's snapshot must be such a file. Only the file's metadata is read. A
/// session environment request gets [`check_binding_change`]'s checks. A
/// command that already committed skips the checks and goes on to be
/// replayed, so a retry still gets its receipt after the snapshot was purged
/// or the directory removed.
pub(crate) async fn check_command(
    journal: &JournalHandle,
    state: &Path,
    action: &ClientAction,
) -> Result<(), ProtocolError> {
    let request = match action {
        ClientAction::Execute(request) => request,
        ClientAction::SessionEnvironment(request) => {
            return check_binding_change(journal, state, request).await;
        }
        _ => return Ok(()),
    };
    let (cwd, environment, created) = match &request.command {
        Command::ForkSession {
            cwd, environment, ..
        } if cwd.is_some() || environment.is_some() => (cwd.clone(), *environment, None),
        Command::CreateSession {
            id,
            environment: Some(environment),
            ..
        } => (None, Some(*environment), Some(*id)),
        _ => return Ok(()),
    };
    let lookup = request.as_ref().clone();
    if journal
        .call(move |store| store.replay_command(&lookup))
        .await
        .map_err(store_error)?
        .is_some()
    {
        return Ok(());
    }
    let state = state.to_owned();
    tokio::task::spawn_blocking(move || {
        if let Some(cwd) = &cwd
            && !canonical_directory(cwd)
        {
            return Err(protocol(
                ErrorCode::InvalidRequest,
                "the fork's working directory must be an existing directory named by its canonical path",
            ));
        }
        let Some(environment) = environment else {
            return Ok(());
        };
        let Err(error) = EnvironmentStore::check_file(&state, environment) else {
            return Ok(());
        };
        Err(match created {
            Some(session_id) => protocol(
                ErrorCode::InvalidRequest,
                "the new chat's environment snapshot disappeared or is not a private file of this user; capture the environment again and retry",
            )
            .with_detail(ErrorDetail::EnvironmentUnavailable {
                session_id,
                environment: Some(environment),
                problem: EnvironmentStore::problem(&error),
            }),
            None => protocol(
                ErrorCode::InvalidRequest,
                "the fork's environment snapshot is missing or is not a private file of this user; capture the environment again",
            ),
        })
    })
    .await
    .map_err(|_| protocol(ErrorCode::Internal, "daemon worker stopped"))?
}

/// Check a `SessionEnvironment` request before it commits: a refresh names
/// a snapshot that loads, whose `SHELL`, when set, is an existing absolute
/// file, and a new directory must exist and be named by its canonical path.
/// A command that already committed skips the checks, so its replay still
/// returns the receipt after the snapshot was purged.
async fn check_binding_change(
    journal: &JournalHandle,
    state: &Path,
    request: &CommandRequest,
) -> Result<(), ProtocolError> {
    let (session_id, environment, cwd) = match &request.command {
        Command::RefreshSessionEnvironment {
            session_id,
            environment,
            cwd,
            ..
        } => (*session_id, Some(*environment), cwd.clone()),
        Command::SetSessionCwdOverride {
            session_id, cwd, ..
        } => (*session_id, None, cwd.clone()),
        _ => {
            return Err(protocol(
                ErrorCode::InvalidRequest,
                "a session environment request carries only an environment refresh or a directory override",
            ));
        }
    };
    let lookup = request.clone();
    if journal
        .call(move |store| store.replay_command(&lookup))
        .await
        .map_err(store_error)?
        .is_some()
    {
        return Ok(());
    }
    let state = state.to_owned();
    tokio::task::spawn_blocking(move || {
        if let Some(environment) = environment {
            check_snapshot(&state, session_id, environment)?;
        }
        if let Some(cwd) = &cwd
            && !canonical_directory(cwd)
        {
            return Err(protocol(
                ErrorCode::InvalidRequest,
                "the working directory must be an existing directory named by its canonical path",
            ));
        }
        Ok(())
    })
    .await
    .map_err(|_| protocol(ErrorCode::Internal, "daemon worker stopped"))?
}

/// Load a snapshot a refresh would bind, keeping only whether it loads and
/// whether its `SHELL` is usable. The values are dropped here.
fn check_snapshot(
    state: &Path,
    session_id: SessionId,
    environment: EnvironmentId,
) -> Result<(), ProtocolError> {
    let refused = |problem: EnvironmentProblem, message: &str| {
        protocol(ErrorCode::InvalidRequest, message).with_detail(
            ErrorDetail::EnvironmentUnavailable {
                session_id,
                environment: Some(environment),
                problem,
            },
        )
    };
    let variables = EnvironmentStore::open(state)
        .and_then(|store| store.load(environment))
        .map_err(|error| {
            let problem = EnvironmentStore::problem(&error);
            let state = match problem {
                EnvironmentProblem::Missing => "is missing",
                EnvironmentProblem::Invalid => "is not a snapshot this build can read",
                _ => "cannot be read",
            };
            refused(
                problem,
                &format!(
                    "the new environment snapshot {state}; capture the environment again and retry"
                ),
            )
        })?;
    let shell = variables
        .iter()
        .find(|(key, _)| key == "SHELL")
        .map(|(_, value)| PathBuf::from(value));
    drop(variables);
    if let Some(shell) = shell
        && (!shell.is_absolute() || !shell.is_file())
    {
        return Err(refused(
            EnvironmentProblem::InvalidShell,
            "the new environment's SHELL is not an existing absolute file; the environment was not refreshed",
        ));
    }
    Ok(())
}

impl Supervisor {
    /// Commit a checked refresh or override, then let what it fixed run
    /// again: goals of the chat and of each descendant it changed that were
    /// blocked on a missing directory or unusable snapshot are re-evaluated,
    /// agents among them paused because their chat could not run resume
    /// once it can, and the agent scheduler looks again at chats it skipped.
    /// A repeated request does the same, since a lost reply or a crash may
    /// have kept the first one from finishing this. Once the change has
    /// committed, the reply is its receipt: a goal that cannot be
    /// re-evaluated is logged and never turns the reply into a refusal.
    pub(super) async fn change_binding(
        &mut self,
        request: CommandRequest,
    ) -> Result<ServerResult, ProtocolError> {
        let execution = self
            .journal
            .call(move |store| store.execute_with_disposition(&request, crate::now_ms()))
            .await
            .map_err(store_error)?;
        if let CommandResult::EnvironmentBound {
            session,
            descendants,
            ..
        } = &execution.outcome.result
        {
            let mut changed = descendants.clone();
            changed.push(session.id);
            self.binding_skips
                .retain(|(session, _)| !changed.contains(session));
            self.reevaluate_binding_blocks(changed.clone()).await;
            for id in changed {
                self.retry_environment_pause(id).await;
            }
            self.notify_agent_scheduler();
        }
        Ok(ServerResult::Command(Box::new(execution.outcome)))
    }

    /// Let goals blocked on their chat's directory or snapshot, and agents
    /// paused because their chat could not run, run again once the chat
    /// could run: the directory or snapshot came back, as on a remounted
    /// volume or a worktree restored by hand, or a change bound the chat
    /// while no executing daemon saw it, such as one committed by a daemon
    /// without a model, an import or a migration. This runs when the daemon
    /// starts and then every [`BINDING_RECHECK_MS`] while such a goal stays
    /// blocked or such an agent stays paused. It makes the check a turn's
    /// admission makes, so a chat that still cannot run keeps its block or
    /// pause and nothing is written for it, unless its problem changed.
    pub(super) async fn recheck_binding_blocks(&mut self) {
        self.binding_recheck_at = None;
        self.recheck_blocked_goals().await;
        self.recheck_paused_agents().await;
    }

    async fn recheck_blocked_goals(&mut self) {
        let blobs = self.blobs.clone();
        let blocked = match self
            .journal
            .call(move |store| goals::binding_blocked(store, &blobs))
            .await
        {
            Ok(found) => {
                for (session, code) in found.unreadable {
                    self.arm_binding_recheck();
                    eprintln!(
                        "quip: the goal of chat {session} could not be read to check its directory and snapshot ({code:?})"
                    );
                }
                found.sessions
            }
            Err(error) => {
                eprintln!(
                    "quip: goals blocked on a directory or snapshot could not be listed ({:?})",
                    error.code()
                );
                self.arm_binding_recheck();
                return;
            }
        };
        let mut fixed = Vec::new();
        for session_id in blocked {
            let session = match self
                .journal
                .call(move |store| store.get_session(session_id))
                .await
            {
                Ok(session) => session,
                Err(error) => {
                    eprintln!(
                        "quip: chat {session_id} could not be read to check its directory and snapshot ({:?})",
                        error.code()
                    );
                    self.arm_binding_recheck();
                    continue;
                }
            };
            match self.prepare_execution(session) {
                Err(ProtocolError {
                    detail:
                        Some(
                            ErrorDetail::MissingWorkingDirectory { .. }
                            | ErrorDetail::EnvironmentUnavailable { .. },
                        ),
                    ..
                }) => self.arm_binding_recheck(),
                // Another refusal blocks the goal again by its own reason.
                _ => fixed.push(session_id),
            }
        }
        if !fixed.is_empty() {
            self.reevaluate_binding_blocks(fixed).await;
        }
    }

    async fn recheck_paused_agents(&mut self) {
        let mut after = None;
        loop {
            let page = match self
                .journal
                .call(move |store| store.environment_paused_agents(after, PAGE))
                .await
            {
                Ok(page) => page,
                Err(error) => {
                    eprintln!(
                        "quip: agents paused because their chat could not run could not be listed ({:?})",
                        error.code()
                    );
                    self.arm_binding_recheck();
                    return;
                }
            };
            let Some(last) = page.last().copied() else {
                return;
            };
            after = Some(last);
            for id in page {
                if self.retry_environment_pause(id).await {
                    self.arm_binding_recheck();
                }
            }
        }
    }

    /// Check whether the agent `id`, paused because its chat could not run,
    /// can run now, and resume it if it can; the scheduler then starts the
    /// turn it waits for. The check first looks only at the metadata of the
    /// snapshot file and the directory, and makes the turn's full
    /// preparation, which reads the snapshot, only once both exist or when
    /// the directory alone is missing for an agent paused for something
    /// else. A chat that still cannot run keeps its pause, and a problem that
    /// changed is recorded with a new notice to the parent. Returns whether
    /// it stays paused for this reason. A failure is logged by chat and error
    /// kind, and the agent stays paused for the next check.
    async fn retry_environment_pause(&mut self, id: AgentId) -> bool {
        let read = self
            .journal
            .call(move |store| match store.get_agent(id) {
                Ok(agent) => Ok(Some((agent, store.get_session(id)?))),
                Err(StoreError::NotFound { .. }) => Ok(None),
                Err(error) => Err(error),
            })
            .await;
        let (agent, session) = match read {
            Ok(Some((agent, session))) if agent.paused_by() == Some(PauseCause::Environment) => {
                (agent, session)
            }
            Ok(_) => return false,
            Err(error) => {
                eprintln!(
                    "quip: agent {id} could not be read to check its directory and snapshot ({:?})",
                    error.code()
                );
                return true;
            }
        };
        let problem = match stat_problem(&self.quip_paths.state, &session) {
            // The preparation checks the snapshot before the directory, so a
            // snapshot problem the metadata shows is the one it would find.
            Some(problem @ BindingProblem::Environment(_)) => Some(problem),
            // A missing directory the pause already names needs no read of
            // the snapshot.
            Some(problem) if agent.reason.as_deref() == Some(problem.reason().as_str()) => {
                Some(problem)
            }
            _ => match self.prepare_execution(session) {
                Ok(_) => None,
                Err(error) => error.detail.as_ref().and_then(BindingProblem::from_detail),
            },
        };
        if let Some(problem) = problem {
            // The same problem again changes nothing.
            if agent.reason.as_deref() == Some(problem.reason().as_str()) {
                return true;
            }
            if let Err(error) = self.pause_for_environment(&agent, problem).await {
                eprintln!(
                    "quip: the pause of agent {id} could not record its problem ({:?})",
                    error.code()
                );
            }
            return true;
        }
        // Another refusal is the scheduler's to handle once the agent is
        // pending again, as for any pending agent.
        let policy = self.coordination.policy(self.coordination.settings());
        match self
            .journal
            .call(move |store| {
                store.resume_agent_after_environment_with_policy(id, &policy, crate::now_ms())
            })
            .await
        {
            Ok(resumed) => {
                if resumed.is_some() {
                    self.notify_agent_scheduler();
                }
                false
            }
            // Another assignment may be using the released slot.
            Err(StoreError::Busy(_)) => true,
            Err(error) => {
                eprintln!(
                    "quip: agent {id} could not be resumed after its directory and snapshot could be used ({:?})",
                    error.code()
                );
                true
            }
        }
    }

    /// Check goals blocked on their chat's directory or snapshot, and agents
    /// paused for it, again in [`BINDING_RECHECK_MS`], unless a check is due
    /// sooner.
    pub(super) fn arm_binding_recheck(&mut self) {
        self.binding_recheck_at
            .get_or_insert(crate::now_ms().saturating_add(BINDING_RECHECK_MS));
    }
}

/// How long a goal blocked on its chat's directory or snapshot waits before
/// the daemon checks again whether the chat could run.
pub(super) const BINDING_RECHECK_MS: TimestampMs = 30_000;

/// What the metadata of `session`'s snapshot file and directory show that
/// keeps its chat from running, in the order a turn's preparation checks
/// them, without reading the snapshot. A snapshot that exists may still be
/// one the preparation cannot use.
fn stat_problem(state: &Path, session: &Session) -> Option<BindingProblem> {
    let Some(environment) = session.environment else {
        return Some(BindingProblem::Environment(EnvironmentProblem::NotBound));
    };
    if let Err(error) = EnvironmentStore::check_file(state, environment) {
        return Some(BindingProblem::Environment(EnvironmentStore::problem(
            &error,
        )));
    }
    let cwd = Path::new(session.effective_cwd());
    (!cwd.is_absolute() || !cwd.is_dir()).then(|| BindingProblem::MissingDirectory {
        path: session.effective_cwd().to_owned(),
    })
}

/// The refusal for a chat whose snapshot cannot be used. It names the
/// recovery and never a variable or value.
pub(crate) fn unavailable(session: &Session, problem: EnvironmentProblem) -> ProtocolError {
    let id = session.id;
    let message = match problem {
        EnvironmentProblem::NotBound => format!(
            "This chat has no captured environment. Run /env refresh in the TUI or `quip session refresh-env {id}`."
        ),
        EnvironmentProblem::InvalidShell => "The captured SHELL is not an existing absolute file. Run /env refresh from a terminal with a valid SHELL.".into(),
        problem => {
            let state = match problem {
                EnvironmentProblem::Missing => "is missing",
                EnvironmentProblem::Invalid => "is not a snapshot this build can read",
                _ => "cannot be read",
            };
            format!(
                "This chat's environment snapshot {state}. Run /env refresh in the TUI or `quip session refresh-env {id}`."
            )
        }
    };
    protocol(ErrorCode::InvalidRequest, message).with_detail(ErrorDetail::EnvironmentUnavailable {
        session_id: id,
        environment: session.environment,
        problem,
    })
}

/// The refusal for a chat whose captured `SHELL` is set but names no
/// absolute file. An ephemeral chat keeps its environment in the daemon's
/// memory and cannot be refreshed, so its recovery is a new ephemeral chat.
pub(crate) fn invalid_shell(session: &Session, ephemeral: bool) -> ProtocolError {
    let refusal = unavailable(session, EnvironmentProblem::InvalidShell);
    if !ephemeral {
        return refusal;
    }
    ProtocolError {
        message: "The captured SHELL is not an existing absolute file. Start a new ephemeral chat from a terminal with a valid SHELL.".into(),
        ..refusal
    }
}

/// The refusal for a chat whose directory is missing, in the upstream words for its
/// prompt. The path is the override when the chat has one.
pub(crate) fn missing_directory(session: &Session) -> ProtocolError {
    let cwd_override = session
        .binding
        .as_ref()
        .and_then(|binding| binding.cwd_override.clone());
    protocol(
        ErrorCode::InvalidRequest,
        format!("Session cwd does not exist: {}", session.effective_cwd()),
    )
    .with_detail(ErrorDetail::MissingWorkingDirectory {
        session_id: session.id,
        cwd: session.cwd.clone(),
        cwd_override,
    })
}

pub(super) fn canonical_directory(cwd: &str) -> bool {
    std::fs::canonicalize(cwd).is_ok_and(|path| path == Path::new(cwd) && path.is_dir())
}

#[cfg(test)]
mod tests;
