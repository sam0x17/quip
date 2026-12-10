//! Checks the daemon makes before a command that binds an environment
//! snapshot or a working directory reaches the journal. They only stat the
//! snapshot file; its values are never read here.

use crate::{
    EnvironmentStore, RuntimeError,
    execution::{protocol, store_error},
    journal::JournalHandle,
};
use quip_types::*;
use std::path::Path;

/// A fork into a chosen directory or snapshot must name an existing directory
/// by its canonical path and a private snapshot file of this user. A command
/// that already committed returns its receipt without the checks, so a retry
/// still succeeds after the snapshot was purged or the directory removed.
pub(crate) async fn check_command(
    journal: &JournalHandle,
    state: &Path,
    action: &ClientAction,
) -> Result<(), ProtocolError> {
    let ClientAction::Execute(request) = action else {
        return Ok(());
    };
    let Command::ForkSession {
        cwd, environment, ..
    } = &request.command
    else {
        return Ok(());
    };
    if cwd.is_none() && environment.is_none() {
        return Ok(());
    }
    let lookup = request.as_ref().clone();
    if journal
        .call(move |store| store.replay_command(&lookup))
        .await
        .map_err(store_error)?
        .is_some()
    {
        return Ok(());
    }
    let (cwd, environment, state) = (cwd.clone(), *environment, state.to_owned());
    tokio::task::spawn_blocking(move || {
        if let Some(cwd) = &cwd
            && !canonical_directory(cwd)
        {
            return Err(protocol(
                ErrorCode::InvalidRequest,
                "the fork's working directory must be an existing directory named by its canonical path",
            ));
        }
        if let Some(environment) = environment
            && EnvironmentStore::check_file(&state, environment).is_err()
        {
            return Err(protocol(
                ErrorCode::InvalidRequest,
                "the fork's environment snapshot is missing or is not a private file of this user; capture the environment again",
            ));
        }
        Ok(())
    })
    .await
    .map_err(|_| protocol(ErrorCode::Internal, "daemon worker stopped"))?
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
