//! What the worker tells the user about a chat's environment snapshot.
//!
//! The attach warnings read only the snapshot file's metadata. `/env` loads
//! the snapshot to compare it with this process's environment by name; the
//! values are dropped here and only counts leave this module.

use super::{TuiError, Update, Worker};
use quip_runtime::EnvironmentStore;
use quip_types::{
    EnvironmentId, EnvironmentProblem, ErrorDetail, ProtocolError, Session, SessionId,
};
use std::{ffi::OsString, path::Path};

/// The status for a persistent chat with no environment, such as an
/// imported chat never bound.
pub(super) const NOT_BOUND: &str =
    "This chat has no captured environment. Use /env refresh to bind this terminal's environment.";

/// The status for a persistent chat whose snapshot file is gone.
pub(super) const SNAPSHOT_MISSING: &str = "This chat's environment snapshot is missing. Use /env refresh to capture this terminal's environment.";

/// The status shown once a persistent chat is shown when nothing can run in
/// it until it is bound to an environment again. A snapshot that exists but
/// cannot be used is left to the first turn, whose refusal says why.
pub(super) fn attach_warning(state: &Path, session: &Session) -> Option<&'static str> {
    match session.environment {
        None => Some(NOT_BOUND),
        Some(id) if EnvironmentStore::is_missing(state, id) => Some(SNAPSHOT_MISSING),
        Some(_) => None,
    }
}

/// The daemon's message for a command refused because the chat's snapshot
/// cannot be used. It names the recovery, so it is shown as it is, without
/// the error code. `None` for any other refusal.
pub(super) fn unavailable(error: &ProtocolError) -> Option<String> {
    matches!(
        error.detail,
        Some(ErrorDetail::EnvironmentUnavailable { .. })
    )
    .then(|| error.message.clone())
}

/// What `/env` shows of a chat's environment, worked out in this client.
pub(crate) struct EnvironmentReport {
    /// The chat as read for the report.
    pub(crate) session: Session,
    pub(crate) snapshot: SnapshotState,
}

/// How a chat's snapshot compares with this terminal's environment. It holds
/// counts, never a variable's name or value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SnapshotState {
    /// The chat has no snapshot, such as an imported chat never bound.
    NotBound,
    /// The snapshot cannot be used: missing, not a private file of this
    /// user, or not one this build can read.
    Unusable(EnvironmentProblem),
    /// The snapshot's variables, and how many names this terminal adds,
    /// removes or sets to another value.
    Loaded { variables: usize, differing: usize },
}

/// How snapshot `environment` in state directory `state` compares with
/// `current` by name.
fn compare(
    state: &Path,
    environment: Option<EnvironmentId>,
    current: Vec<(OsString, OsString)>,
) -> SnapshotState {
    let Some(id) = environment else {
        return SnapshotState::NotBound;
    };
    match EnvironmentStore::open(state).and_then(|store| store.diff_names(id, current)) {
        Ok(diff) => SnapshotState::Loaded {
            variables: diff.snapshot,
            differing: diff.differing(),
        },
        Err(error) => SnapshotState::Unusable(EnvironmentStore::problem(&error)),
    }
}

impl Worker {
    /// `/env`: the chat as the daemon has it now, and its snapshot compared
    /// with this process's environment.
    pub(super) async fn show_environment(&mut self, id: SessionId) -> Result<(), TuiError> {
        let session = self.session(id).await?;
        let (state, environment) = (self.paths.state.clone(), session.environment);
        let snapshot = tokio::task::spawn_blocking(move || {
            compare(&state, environment, std::env::vars_os().collect())
        })
        .await
        .map_err(|_| TuiError::Message("the environment comparison stopped".into()))?;
        self.emit(Update::Environment(Box::new(EnvironmentReport {
            session,
            snapshot,
        })))
        .await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_types::{BranchId, EnvironmentId, EnvironmentProblem, ErrorCode, SessionId};
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn a_chat_without_a_usable_snapshot_file_is_named_and_others_are_not() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let state = directory.path();
        let id = SessionId::new();
        let mut session = Session {
            id,
            root_id: id,
            parent_id: None,
            copied_from: None,
            cwd: "/".into(),
            name: "chat".into(),
            environment: None,
            active_branch: BranchId::new(),
            metadata_revision: 1,
            created_at: 1,
            updated_at: 1,
            archived: false,
            binding: None,
        };
        assert_eq!(attach_warning(state, &session), Some(NOT_BOUND));
        session.environment = Some(EnvironmentId::new());
        assert_eq!(attach_warning(state, &session), Some(SNAPSHOT_MISSING));
        let store = EnvironmentStore::open(state).unwrap();
        let id = store.save([("KEY".into(), "value".into())]).unwrap();
        session.environment = Some(id);
        assert_eq!(attach_warning(state, &session), None);
        store.discard(id).unwrap();
        assert_eq!(attach_warning(state, &session), Some(SNAPSHOT_MISSING));
    }

    #[test]
    fn only_an_environment_refusal_is_shown_without_its_code() {
        let message = "This chat has no captured environment. Run /env refresh in the TUI or `quip session refresh-env ID`.";
        let error = ProtocolError::new(ErrorCode::InvalidRequest, message);
        assert_eq!(unavailable(&error), None);
        let error = error.with_detail(ErrorDetail::EnvironmentUnavailable {
            session_id: SessionId::new(),
            environment: None,
            problem: EnvironmentProblem::NotBound,
        });
        assert_eq!(unavailable(&error).as_deref(), Some(message));
    }

    #[test]
    fn a_snapshot_is_compared_with_an_environment_by_name() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let store = EnvironmentStore::open(directory.path()).unwrap();
        let pairs = |pairs: &[(&str, &str)]| -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
            pairs
                .iter()
                .map(|(name, value)| (name.into(), value.into()))
                .collect()
        };
        let snapshot = store
            .save(pairs(&[
                ("KEPT", "1"),
                ("CHANGED", "old"),
                ("REMOVED", "x"),
            ]))
            .unwrap();
        let current = pairs(&[("KEPT", "1"), ("CHANGED", "new"), ("ADDED", "y")]);
        assert_eq!(
            compare(directory.path(), Some(snapshot), current.clone()),
            SnapshotState::Loaded {
                variables: 3,
                differing: 3,
            }
        );
        assert_eq!(
            compare(directory.path(), None, current.clone()),
            SnapshotState::NotBound
        );
        let path = directory
            .path()
            .join("environments")
            .join(format!("{snapshot}.json"));
        std::fs::write(&path, b"{").unwrap();
        assert_eq!(
            compare(directory.path(), Some(snapshot), current.clone()),
            SnapshotState::Unusable(EnvironmentProblem::Invalid)
        );
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            compare(directory.path(), Some(snapshot), current),
            SnapshotState::Unusable(EnvironmentProblem::Unreadable)
        );
    }
}
