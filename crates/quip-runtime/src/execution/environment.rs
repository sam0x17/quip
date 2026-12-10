//! Checks the daemon makes before a command that binds an environment
//! snapshot or a working directory reaches the journal. They only stat the
//! snapshot file; its values are never read here.

use crate::{
    EnvironmentStore,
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

fn canonical_directory(cwd: &str) -> bool {
    std::fs::canonicalize(cwd).is_ok_and(|path| path == Path::new(cwd) && path.is_dir())
}
