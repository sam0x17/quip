//! Checks the daemon makes before a command that binds an environment
//! snapshot or a working directory reaches the journal, and what a changed
//! binding lets run again. Snapshot values are read only to check that a
//! snapshot loads and that its `SHELL` is usable; they never reach a reply.

use crate::{
    EnvironmentStore, RuntimeError,
    execution::{Supervisor, goals, protocol, store_error},
    journal::JournalHandle,
};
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
                problem: problem(&error),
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
            let problem = problem(&error);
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
    /// and the agent scheduler looks again at chats it skipped. A repeated
    /// request does the same, since a lost reply or a crash may have kept the
    /// first one from finishing this. Once the change has committed, the
    /// reply is its receipt: a goal that cannot be re-evaluated is logged and
    /// never turns the reply into a refusal.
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
            self.reevaluate_binding_blocks(changed).await;
            self.notify_agent_scheduler();
        }
        Ok(ServerResult::Command(Box::new(execution.outcome)))
    }

    /// Let goals blocked on their chat's directory or snapshot run again once
    /// the chat could run: the directory or snapshot came back, as on a
    /// remounted volume, or a change bound the chat while no executing daemon
    /// saw it, such as one committed by a daemon without a model, an import
    /// or a migration. This runs when the daemon starts and then every
    /// [`BINDING_RECHECK_MS`] while such a goal stays blocked. It makes the
    /// check a goal's admission makes, so a chat that still cannot run keeps
    /// its block and nothing is written for it.
    pub(super) async fn recheck_binding_blocks(&mut self) {
        self.binding_recheck_at = None;
        let blobs = self.blobs.clone();
        let blocked = match self
            .journal
            .call(move |store| goals::binding_blocked(store, &blobs))
            .await
        {
            Ok(found) => {
                for (session, code) in found.unreadable {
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

    /// Check goals blocked on their chat's directory or snapshot again in
    /// [`BINDING_RECHECK_MS`], unless a check is due sooner.
    pub(super) fn arm_binding_recheck(&mut self) {
        self.binding_recheck_at
            .get_or_insert(crate::now_ms().saturating_add(BINDING_RECHECK_MS));
    }
}

/// How long a goal blocked on its chat's directory or snapshot waits before
/// the daemon checks again whether the chat could run.
pub(super) const BINDING_RECHECK_MS: TimestampMs = 30_000;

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

/// The refusal for a chat whose directory is missing, in Pi's words for its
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

/// What kept a snapshot from loading, from the store's error. The store's
/// messages never hold a value.
pub(crate) fn problem(error: &RuntimeError) -> EnvironmentProblem {
    match error {
        RuntimeError::Io(error) if error.kind() == std::io::ErrorKind::NotFound => {
            EnvironmentProblem::Missing
        }
        RuntimeError::State(message) if message != crate::environment::NOT_PRIVATE => {
            EnvironmentProblem::Invalid
        }
        _ => EnvironmentProblem::Unreadable,
    }
}

fn canonical_directory(cwd: &str) -> bool {
    std::fs::canonicalize(cwd).is_ok_and(|path| path == Path::new(cwd) && path.is_dir())
}

#[cfg(test)]
mod tests;
